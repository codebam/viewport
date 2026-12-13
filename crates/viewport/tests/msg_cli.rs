// SPDX-License-Identifier: GPL-3.0-or-later
//
// `viewport msg` against a compositor that is really running.
//
// The unit tests in src/msg.rs cover what a command line turns into. What they
// cannot cover is the half that only exists once there is a socket on the other
// end: that a query prints its answer and stops waiting, that a refusal comes
// back as a failure rather than as silence, and that discovery finds the
// session it was told about.

mod common;

use common::Compositor;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

impl Compositor {
    /// One for this suite, whose sockets live under their own prefix.
    ///
    /// `viewport-msg-` rather than the shared `viewport-test-`: the suites run
    /// at the same time and a tag like `quit` is used by more than one of them,
    /// so the prefix is what keeps two compositors off one socket path.
    fn for_msg(tag: &str) -> Self {
        Self::builder(tag).prefix("viewport-msg").start()
    }

    /// `viewport msg --socket <this one> ...`, run to completion.
    fn msg(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_viewport"))
            .args(["msg", "--socket"])
            .arg(&self.socket)
            .args(args)
            // Discovery must not reach past `--socket` to a session the
            // developer is sitting in.
            .env_remove("VIEWPORT_SOCKET")
            .env_remove("WAYLAND_DISPLAY")
            .output()
            .expect("could not run viewport msg")
    }

    /// The same, left running, for `subscribe`.
    fn spawn_msg(&self, args: &[&str]) -> Child {
        Command::new(env!("CARGO_BIN_EXE_viewport"))
            .args(["msg", "--socket"])
            .arg(&self.socket)
            .args(args)
            .env_remove("VIEWPORT_SOCKET")
            .env_remove("WAYLAND_DISPLAY")
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("could not run viewport msg")
    }
}

fn lines(output: &Output) -> Vec<serde_json::Value> {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap_or_else(|e| panic!("{line}: {e}")))
        .collect()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn a_query_prints_its_answer_and_stops() {
    let compositor = Compositor::for_msg("output-query");

    let started = Instant::now();
    let output = compositor.msg(&["-t", "output.query"]);
    assert!(output.status.success(), "{}", stderr(&output));

    let printed = lines(&output);
    assert_eq!(printed.len(), 1, "one answer, not the whole broadcast");
    assert_eq!(printed[0]["type"], "output.layout");
    assert!(
        printed[0]["outputs"]
            .as_array()
            .is_some_and(|o| !o.is_empty()),
        "the headless backend has an output: {}",
        printed[0]
    );
    // The answer arrives at once; the timeout is only there for the case where
    // it does not.
    assert!(started.elapsed() < Duration::from_secs(2));
}

/// `view.query` is answered with a `config` and a `view.added` per window, and
/// nothing says where it ends — so the end is a gap, and the client has to stop
/// on one rather than on a message.
#[test]
fn an_answer_of_several_messages_is_printed_whole() {
    let compositor = Compositor::for_msg("view-query");

    let output = compositor.msg(&["-t", "view.query"]);
    assert!(output.status.success(), "{}", stderr(&output));

    let printed = lines(&output);
    assert_eq!(printed[0]["type"], "config", "{printed:?}");
    // No windows in a fresh headless session, so the config is the whole of it
    // — and the unrelated broadcasts on the same socket are not printed.
    assert!(
        printed.iter().all(|event| event["type"] == "config"),
        "{printed:?}"
    );
}

#[test]
fn pretty_indents_and_plain_does_not() {
    let compositor = Compositor::for_msg("pretty");

    let plain = compositor.msg(&["-t", "output.query"]);
    let pretty = compositor.msg(&["-t", "output.query", "--pretty"]);

    assert_eq!(String::from_utf8_lossy(&plain.stdout).lines().count(), 1);
    assert!(
        String::from_utf8_lossy(&pretty.stdout).lines().count() > 1,
        "--pretty should span lines"
    );
}

/// The one object `--json` promises.
///
/// `from_str` over the whole of stdout is the check as well as the parse: it
/// only succeeds if there is nothing on the stream but that one value, which
/// is what makes the flag worth having.
fn one_object(output: &Output) -> serde_json::Value {
    let text = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value = serde_json::from_str(text.trim())
        .unwrap_or_else(|e| panic!("stdout is not one JSON object ({e}): {text:?}"));
    assert!(parsed.is_object(), "one object, not an array: {parsed}");
    parsed
}

/// `--json` answers a query with one object that names the question and
/// carries the events, so a script parses one thing however many messages the
/// answer turned out to be.
#[test]
fn json_prints_a_query_as_one_object() {
    let compositor = Compositor::for_msg("json-query");

    let output = compositor.msg(&["-t", "output.query", "--json"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stderr(&output).is_empty(), "{}", stderr(&output));

    let printed = one_object(&output);
    assert_eq!(printed["type"], "reply", "{printed}");
    assert_eq!(printed["sent"], "output.query", "{printed}");

    let events = printed["events"].as_array().expect("an events array");
    assert_eq!(
        events.len(),
        1,
        "one answer, not the whole broadcast: {printed}"
    );
    assert_eq!(events[0]["type"], "output.layout");
    assert!(
        events[0]["outputs"]
            .as_array()
            .is_some_and(|outputs| !outputs.is_empty()),
        "the headless backend has an output: {printed}"
    );

    // Still one object when indented: `--pretty` changes the layout of the
    // answer, not its shape.
    let pretty = compositor.msg(&["-t", "output.query", "--json", "--pretty"]);
    assert!(pretty.status.success(), "{}", stderr(&pretty));
    assert!(one_object(&pretty)["events"].is_array());
}

/// `view.query` is answered with several messages and nothing marks the end,
/// so this is the case `--json` exists for: a caller that would otherwise
/// have to read until a gap gets one object instead.
#[test]
fn json_prints_a_multi_message_answer_as_one_object() {
    let compositor = Compositor::for_msg("json-view-query");

    let output = compositor.msg(&["-t", "view.query", "--json"]);
    assert!(output.status.success(), "{}", stderr(&output));

    let printed = one_object(&output);
    assert_eq!(printed["type"], "reply");
    assert_eq!(printed["sent"], "view.query");
    let events = printed["events"].as_array().expect("an events array");
    assert_eq!(events[0]["type"], "config", "{printed}");
    assert!(
        events.iter().all(|event| event["type"] == "config"),
        "only the answer is in it: {printed}"
    );
}

/// A refusal is an answer too, and a caller that asked for JSON must be able
/// to read it as one — with the exit status still saying it failed.
#[test]
fn json_reports_a_refusal_as_one_object_and_a_failure() {
    let compositor = Compositor::for_msg("json-refused");

    let output = compositor.msg(&[
        "-t",
        "output.hdr",
        "--name",
        "NOPE-1",
        "--enabled",
        "true",
        "--json",
    ]);

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(
        stderr(&output).is_empty(),
        "--json keeps prose off both streams: {}",
        stderr(&output)
    );

    let printed = one_object(&output);
    assert_eq!(printed["type"], "error", "{printed}");
    assert_eq!(printed["sent"], "output.hdr", "{printed}");
    assert!(
        printed["message"]
            .as_str()
            .is_some_and(|message| message.contains("output.hdr: no such output")),
        "{printed}"
    );
    assert_eq!(
        printed["events"].as_array().map(Vec::len),
        Some(0),
        "a refusal that collected nothing still names an empty events: {printed}"
    );
}

/// A usage mistake is a failure the caller typed, and `--json` promises one
/// object for that too: still exit 2, so it reads as the mistake it is, but
/// stdout parses as the one object either way.
#[test]
fn json_reports_a_usage_mistake_as_one_object() {
    let output = Command::new(env!("CARGO_BIN_EXE_viewport"))
        .args(["msg", "--json", "-t", "view.focus"])
        .output()
        .expect("could not run viewport msg");

    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(
        stderr(&output).is_empty(),
        "--json keeps prose off both streams: {}",
        stderr(&output)
    );
    let printed = one_object(&output);
    assert_eq!(printed["type"], "error", "{printed}");
    assert_eq!(printed["sent"], "view.focus", "{printed}");
    assert!(
        printed["message"]
            .as_str()
            .is_some_and(|message| message.contains("missing field `id`")),
        "{printed}"
    );
    assert_eq!(
        printed["events"].as_array().map(Vec::len),
        Some(0),
        "{printed}"
    );

    // No type was ever named, so there is nothing to name: `sent` is null
    // and the object is still the one thing on stdout.
    let unnamed = Command::new(env!("CARGO_BIN_EXE_viewport"))
        .args(["msg", "--json"])
        .output()
        .expect("could not run viewport msg");
    assert_eq!(unnamed.status.code(), Some(2), "{}", stderr(&unnamed));
    let printed = one_object(&unnamed);
    assert_eq!(printed["type"], "error", "{printed}");
    assert!(printed["sent"].is_null(), "{printed}");
}

/// `view.query` can collect some of its answer and then be refused, and the
/// events that already arrived are part of that answer: the error object
/// carries them rather than reporting only that the rest failed.
#[test]
fn json_keeps_the_events_a_failed_query_already_collected() {
    use std::io::Write as _;
    let path = format!("/tmp/viewport-json-{}-partial.sock", std::process::id());
    let _ = std::fs::remove_file(&path);
    let listener = std::os::unix::net::UnixListener::bind(&path).expect("bind");
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("chmod");
    }
    let accepting = std::thread::spawn(move || {
        let (stream, _) = listener.accept().expect("a client");
        let mut reader = BufReader::new(stream.try_clone().expect("a clone"));
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) > 0 {
            let _ = (&stream).write_all(b"{\"type\":\"config\",\"layout\":\"tiling\"}\n");
            let _ = (&stream).write_all(
                b"{\"type\":\"error\",\"context\":\"view.query\",\"message\":\"boom after partial\"}\n",
            );
        }
        std::thread::sleep(Duration::from_millis(200));
    });

    let output = Command::new(env!("CARGO_BIN_EXE_viewport"))
        .args(["msg", "--socket", &path, "-t", "view.query", "--json"])
        .output()
        .expect("could not run viewport msg");

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(stderr(&output).is_empty(), "{}", stderr(&output));
    let printed = one_object(&output);
    assert_eq!(printed["type"], "error", "{printed}");
    assert_eq!(printed["sent"], "view.query", "{printed}");
    assert!(
        printed["message"]
            .as_str()
            .is_some_and(|message| message.contains("boom after partial")),
        "{printed}"
    );
    let events = printed["events"].as_array().expect("an events array");
    assert_eq!(events.len(), 1, "{printed}");
    assert_eq!(events[0]["type"], "config", "{printed}");

    let _ = accepting.join();
    let _ = std::fs::remove_file(&path);
}

/// The failure that never reaches a compositor is still one object: a script
/// that pipes this into a parser gets something to read either way.
#[test]
fn json_reports_a_connection_that_fails_as_one_object() {
    let output = Command::new(env!("CARGO_BIN_EXE_viewport"))
        .args([
            "msg",
            "--socket",
            "/tmp/viewport-json-nothing-here.sock",
            "-t",
            "quit",
            "--json",
        ])
        .env_remove("VIEWPORT_SOCKET")
        .env_remove("WAYLAND_DISPLAY")
        .output()
        .expect("could not run viewport msg");

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let printed = one_object(&output);
    assert_eq!(printed["type"], "error", "{printed}");
    assert_eq!(printed["sent"], "quit", "{printed}");
    assert!(
        printed["message"]
            .as_str()
            .is_some_and(|message| message.contains("could not connect")),
        "{printed}"
    );
}

/// Without the flag nothing about the format changes: one JSON message per
/// line, the compositor's own events and no wrapper around them.
#[test]
fn json_leaves_the_plain_format_alone() {
    let compositor = Compositor::for_msg("json-plain");

    let output = compositor.msg(&["-t", "output.query"]);
    assert!(output.status.success(), "{}", stderr(&output));

    let printed = lines(&output);
    assert_eq!(printed.len(), 1, "{printed:?}");
    assert_eq!(printed[0]["type"], "output.layout");
    assert!(printed[0].get("events").is_none(), "{printed:?}");
    assert!(printed[0].get("sent").is_none(), "{printed:?}");
}

/// A query with no compositor behind the socket times out, and `--json` says
/// so in the shape it promised rather than as prose.
#[test]
fn json_reports_a_timeout_as_one_object() {
    let path = format!("/tmp/viewport-json-{}-mute.sock", std::process::id());
    let _ = std::fs::remove_file(&path);
    let listener = std::os::unix::net::UnixListener::bind(&path).expect("bind");
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("chmod");
    }
    let accepting = std::thread::spawn(move || {
        let _kept = listener.accept();
        std::thread::sleep(Duration::from_secs(3));
    });

    let output = Command::new(env!("CARGO_BIN_EXE_viewport"))
        .args([
            "msg",
            "--socket",
            &path,
            "--timeout",
            "0.5",
            "-t",
            "output.query",
            "--json",
        ])
        .output()
        .expect("could not run viewport msg");

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let printed = one_object(&output);
    assert_eq!(printed["type"], "error", "{printed}");
    assert!(
        printed["message"]
            .as_str()
            .is_some_and(|message| message.contains("output.layout")),
        "the refusal names what never came: {printed}"
    );

    let _ = accepting.join();
    let _ = std::fs::remove_file(&path);
}

/// A message that is only ever acknowledged has no events, and `--json` still
/// answers with one object — an empty `events` is the answer.
#[test]
fn json_prints_a_message_with_no_reply_as_one_object() {
    let compositor = Compositor::for_msg("json-no-reply");

    let output = compositor.msg(&["-t", "output.confirm", "--json"]);
    assert!(output.status.success(), "{}", stderr(&output));

    let printed = one_object(&output);
    assert_eq!(printed["type"], "reply", "{printed}");
    assert_eq!(printed["sent"], "output.confirm", "{printed}");
    assert_eq!(
        printed["events"].as_array().map(Vec::len),
        Some(0),
        "{printed}"
    );
}

/// A message with no reply is still not a message with no answer: the handler
/// can turn it down, and a send that returned as soon as the bytes were gone
/// would report success for a message the compositor threw away.
#[test]
fn a_refusal_from_the_handler_comes_back_as_a_failure() {
    let compositor = Compositor::for_msg("refused");

    // Well-formed, dispatched, and turned down: there is no such monitor.
    let output = compositor.msg(&["-t", "output.hdr", "--name", "NOPE-1", "--enabled", "true"]);

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("output.hdr: no such output"),
        "{}",
        stderr(&output)
    );

    // And the ordinary case still passes, at the same cost.
    let accepted = compositor.msg(&["-t", "output.confirm"]);
    assert!(accepted.status.success(), "{}", stderr(&accepted));
}

/// The colour conversion an HDR output needs is the renderer's, and only the
/// Vulkan one has it: `ColourSettings` for GLES is two empty functions, so a
/// display programmed into BT.2020/PQ there is lit with an SDR image — washed
/// out — while every client is told it is HDR. The connector can say it takes
/// HDR and the renderer still cannot deliver it, so the refusal has to name
/// the renderer.
///
/// A headless compositor draws with GLES (see `headless::renderer`), which is
/// what makes the refusal pinnable here: a real session that fell back to
/// OpenGL — a VM, `VIEWPORT_RENDERER=gles`, a Vulkan bring-up failure — takes
/// the same path, and it has no DRM output a test could stand up.
#[test]
fn hdr_is_refused_when_the_renderer_has_no_colour_pipeline() {
    let compositor = Compositor::for_msg("hdr-gles");

    let output = compositor.msg(&[
        "-t",
        "output.hdr",
        "--name",
        "HEADLESS-1",
        "--enabled",
        "true",
    ]);

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("no colour pipeline"),
        "the refusal has to say the renderer is why: {}",
        stderr(&output)
    );

    // And nothing records a screen in HDR that is drawing SDR: the layout is
    // what the shell draws its badge from, and `hdr_capable` is what offers
    // the toggle — and what `sync_auto_hdr` consults before switching one on.
    let layout = compositor.msg(&["-t", "output.query"]);
    assert!(layout.status.success(), "{}", stderr(&layout));
    let printed = lines(&layout);
    let headless = printed[0]["outputs"]
        .as_array()
        .expect("an outputs array")
        .iter()
        .find(|output| output["name"] == "HEADLESS-1")
        .expect("the headless output");
    assert_eq!(headless["hdr"], false, "{headless}");
    assert_eq!(headless["hdr_capable"], false, "{headless}");
}

/// `--raw` is the escape hatch, and it goes through the compositor's own parser
/// on the way out — so a message it would refuse is refused here, where the
/// complaint lands on the terminal that typed it.
#[test]
fn raw_is_checked_before_it_is_sent() {
    let compositor = Compositor::for_msg("raw");

    let output = compositor.msg(&["--raw", r#"{"type":"view.focus","id":"seven"}"#]);
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("view.focus"),
        "{}",
        stderr(&output)
    );

    let unknown = compositor.msg(&["--raw", r#"{"type":"view.teleport"}"#]);
    assert_eq!(unknown.status.code(), Some(2), "{}", stderr(&unknown));
    assert!(
        stderr(&unknown).contains("view.teleport"),
        "{}",
        stderr(&unknown)
    );
}

#[test]
fn a_command_reaches_the_shell_as_a_keybinding_would() {
    let compositor = Compositor::for_msg("shell-command");

    // Watching first, so nothing is missed between the two.
    let mut watcher = compositor.spawn_msg(&["-t", "subscribe", "shell.command"]);
    let mut reader = BufReader::new(watcher.stdout.take().expect("piped"));

    // The watcher's connection has to exist before the message is sent and
    // there is no handshake to wait on, so the message is sent over and over
    // until the read below returns — which it does on the first one that
    // arrives after the subscriber is connected.
    let socket = compositor.socket.clone();
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop = done.clone();
    let sending = std::thread::spawn(move || {
        while !stop.load(std::sync::atomic::Ordering::Relaxed) {
            let sent = Command::new(env!("CARGO_BIN_EXE_viewport"))
                .args(["msg", "--socket"])
                .arg(&socket)
                .args([
                    "-t",
                    "shell.command",
                    "--command",
                    "output.focus",
                    "--args",
                    "right",
                ])
                .env_remove("VIEWPORT_SOCKET")
                .env_remove("WAYLAND_DISPLAY")
                .output();
            match sent {
                // The compositor is gone, which means the test is over.
                Ok(sent) if !sent.status.success() => return,
                Err(_) => return,
                _ => {}
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    });

    let mut line = String::new();
    let read = reader.read_line(&mut line);
    done.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = watcher.kill();
    let _ = watcher.wait();
    let _ = sending.join();

    assert!(read.map(|n| n > 0).unwrap_or(false), "nothing was printed");
    let seen: serde_json::Value = serde_json::from_str(line.trim()).expect("JSON");

    assert_eq!(seen["type"], "shell.command");
    assert_eq!(seen["command"], "output.focus");
    assert_eq!(seen["args"][0], "right");
}

#[test]
fn subscribe_prints_only_what_it_was_asked_for() {
    let compositor = Compositor::for_msg("subscribe");

    let mut watcher = compositor.spawn_msg(&["-t", "subscribe", "status.update"]);
    let mut reader = BufReader::new(watcher.stdout.take().expect("piped"));

    // status.update is a broadcast on a timer, so this needs no prompting.
    let mut line = String::new();
    let read = reader.read_line(&mut line);
    let _ = watcher.kill();
    let _ = watcher.wait();

    assert!(read.map(|n| n > 0).unwrap_or(false), "nothing was printed");
    let event: serde_json::Value = serde_json::from_str(line.trim()).expect("JSON");
    assert_eq!(event["type"], "status.update");
}

#[test]
fn quit_stops_the_compositor() {
    let mut compositor = Compositor::for_msg("quit");

    let output = compositor.msg(&["-t", "quit"]);
    assert!(output.status.success(), "{}", stderr(&output));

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

#[test]
fn a_socket_with_nothing_behind_it_says_so() {
    let output = Command::new(env!("CARGO_BIN_EXE_viewport"))
        .args([
            "msg",
            "--socket",
            "/tmp/viewport-nothing-here.sock",
            "-t",
            "quit",
        ])
        .output()
        .expect("could not run viewport msg");

    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).contains("could not connect"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn help_is_help_and_not_an_error() {
    let output = Command::new(env!("CARGO_BIN_EXE_viewport"))
        .args(["msg", "--help"])
        .output()
        .expect("could not run viewport msg");

    assert!(output.status.success());
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("usage: viewport msg"), "{text}");
    // Every message it can send is listed, because there is nowhere else to
    // look them up from a terminal.
    assert!(text.contains("view.focus"), "{text}");
    assert!(text.contains("output.configure"), "{text}");
    assert!(text.contains("subscribe"), "{text}");
}

/// The compositor's own help, which is where `msg` is discovered from.
///
/// It has to answer without a seat, a GPU or a display — asking what the
/// options are is the one thing that must work on the machine where nothing
/// else does.
#[test]
fn the_compositor_says_what_it_takes() {
    for flag in ["--help", "-h"] {
        let output = Command::new(env!("CARGO_BIN_EXE_viewport"))
            .arg(flag)
            .output()
            .expect("could not run viewport");

        assert!(output.status.success(), "{}", stderr(&output));
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(text.contains("usage: viewport"), "{text}");
        assert!(text.contains("viewport msg"), "{text}");
        assert!(text.contains("--drm"), "{text}");
        assert!(text.contains("--shell-backend"), "{text}");
        // No tracing above the answer, and nothing started.
        assert!(stderr(&output).is_empty(), "{}", stderr(&output));
    }
}

#[test]
fn a_query_with_no_compositor_behind_the_socket_times_out_rather_than_hanging() {
    // A socket that accepts and never answers, which is what a compositor
    // wedged in a render looks like from here.
    let path = format!("/tmp/viewport-msg-{}-mute.sock", std::process::id());
    let _ = std::fs::remove_file(&path);
    let listener = std::os::unix::net::UnixListener::bind(&path).expect("bind");
    // The CLI now refuses a socket that is not the user's and mode 0600.
    // That is what a real compositor's control socket is; the mock has to
    // match it or this test would exercise validation instead of the timeout.
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("chmod");
    }
    let accepting = std::thread::spawn(move || {
        // Held open until the test is done with it.
        let _kept = listener.accept();
        std::thread::sleep(Duration::from_secs(3));
    });

    let started = Instant::now();
    let output = Command::new(env!("CARGO_BIN_EXE_viewport"))
        .args([
            "msg",
            "--socket",
            &path,
            "--timeout",
            "0.5",
            "-t",
            "output.query",
        ])
        .output()
        .expect("could not run viewport msg");

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("output.layout"),
        "{}",
        stderr(&output)
    );
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "waited too long"
    );

    let _ = accepting.join();
    let _ = std::fs::remove_file(&path);
}

/// A message nothing answers is only ever confirmed by the barrier sent behind
/// it, so a compositor that says nothing at all leaves the outcome unknown —
/// and an unknown outcome is not a success. Exit 0 there would be a claim the
/// client cannot make; `--timeout` is how long it gives the confirmation.
#[test]
fn a_message_the_compositor_never_confirms_is_a_failure() {
    let path = format!("/tmp/viewport-msg-{}-silent.sock", std::process::id());
    let _ = std::fs::remove_file(&path);
    let listener = std::os::unix::net::UnixListener::bind(&path).expect("bind");
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("chmod");
    }
    let accepting = std::thread::spawn(move || {
        // Taken and then silent, held open past the client's own wait: a close
        // would be an answer, and the point of this one is that none arrives.
        let _kept = listener.accept();
        std::thread::sleep(Duration::from_secs(2));
    });

    let output = Command::new(env!("CARGO_BIN_EXE_viewport"))
        .args([
            "msg",
            "--socket",
            &path,
            "--timeout",
            "0.5",
            "-t",
            "view.visible",
            "--id",
            "1",
        ])
        .output()
        .expect("could not run viewport msg");

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("view.visible"),
        "the complaint names the message nobody confirmed: {}",
        stderr(&output)
    );

    let _ = accepting.join();
    let _ = std::fs::remove_file(&path);
}

/// `$VIEWPORT_SOCKET` is what the compositor exports, so anything started from
/// a session is already pointed at that session and needs no flag.
#[test]
fn the_socket_is_found_from_the_environment() {
    let compositor = Compositor::for_msg("discovery");

    let output = Command::new(env!("CARGO_BIN_EXE_viewport"))
        .args(["msg", "-t", "output.query"])
        .env("VIEWPORT_SOCKET", &compositor.socket)
        .output()
        .expect("could not run viewport msg");

    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(lines(&output)[0]["type"], "output.layout");
}

/// `--rules` is JSON on every message that takes it except the keymap's, where
/// it is an xkb rules *name*.
///
/// The global string table used to hold `rules`, so the two rule setters sent
/// `'[]'` as the string "[]" and the compositor refused them with a type
/// error — the documented spelling, refused.
#[test]
fn the_rule_setters_take_json() {
    let compositor = Compositor::for_msg("rules-json");

    let output = compositor.msg(&["-t", "config.layer_rules", "--rules", "[]"]);
    assert!(output.status.success(), "{}", stderr(&output));

    let output = compositor.msg(&["-t", "config.workspaces", "--rules", "{}"]);
    assert!(output.status.success(), "{}", stderr(&output));

    // And the keymap's own rules keep being a name.
    let output = compositor.msg(&["-t", "config.keyboard", "--rules", "evdev"]);
    assert!(output.status.success(), "{}", stderr(&output));
}

/// A value of one declared wire type, spelled the way `-t` takes it.
///
/// `None` for a type this test has not been taught, which is a failure rather
/// than a skip: a new field of a shape nobody has written a sample for is
/// exactly the case where the typed CLI and the protocol can part company, and
/// silently sending nothing would hide it.
fn sample(ty: &str) -> Option<&'static str> {
    Some(match ty {
        "bool" => "true",
        // Ids, codes, counts. `1` is a real view id on the wire's own terms and
        // is not a special case anywhere (`view_id` refuses nothing inside
        // `0..=u32::MAX`).
        "u8" | "u32" | "u64" | "usize" | "i32" | "i64" => "1",
        "f64" => "0.5",
        // A word rather than a number or `true`, so a field that is typed as a
        // string on the wire cannot be mistaken for a parsed JSON literal.
        "String" | "Secret" => "sample",
        // Every list on this socket accepts an empty one, and one says nothing
        // about the element type this test would otherwise have to build.
        ty if ty.starts_with("Vec<") => "[]",
        _ => return None,
    })
}

/// Every `Request` variant, driven through the typed CLI.
///
/// The tables behind `-t` are written by hand, so a variant added to
/// `viewport_ipc::Request` and forgotten there is a type the compositor
/// dispatches, the shell sends and `--raw` can spell — and that the typed CLI
/// answers with "unknown message type" and exit 2. The unit tests beside the
/// table compare its names against the enum, which is the same set written
/// twice; this asks the built binary instead, for each variant the enum itself
/// declares (`viewport_ipc::schema::request_variants`), with a value for every
/// field the wire type requires.
///
/// No compositor is behind the socket, deliberately: a message the CLI builds
/// and the protocol parser accepts gets as far as connecting and fails there
/// with exit 1. Exit 2 is the CLI refusing the invocation, which leaves only
/// the two ways this can go wrong — a type the table has never heard of, and a
/// field the row does not carry — both of which arrive here as one more line in
/// the failure.
#[test]
fn every_request_variant_is_sendable() {
    // Named, not discovered: this connects to nothing, and a real session's
    // socket must not be reachable from a test.
    let socket = format!("/tmp/viewport-msg-no-socket-{}.sock", std::process::id());
    let _ = std::fs::remove_file(&socket);

    let variants = viewport_ipc::schema::request_variants();
    assert!(!variants.is_empty(), "the schema walk found no variants");

    let mut refused: Vec<String> = Vec::new();
    for variant in &variants {
        let mut args: Vec<String> = vec![
            "msg".into(),
            "--socket".into(),
            socket.clone(),
            "-t".into(),
            variant.wire_name.into(),
        ];
        let mut spellable = true;
        for field in &variant.fields {
            // Absent is what an `Option` field means, and the defaults behind
            // it are part of the protocol rather than something a test should
            // be sending over the top of.
            if field.ty.starts_with("Option<") {
                continue;
            }
            match sample(&field.ty) {
                Some(value) => {
                    args.push(format!("--{}", field.name));
                    args.push(value.into());
                }
                None => {
                    refused.push(format!(
                        "{}: no sample for `{}` of type `{}`",
                        variant.wire_name, field.name, field.ty
                    ));
                    spellable = false;
                }
            }
        }
        if !spellable {
            continue;
        }

        let output = Command::new(env!("CARGO_BIN_EXE_viewport"))
            .args(&args)
            .env_remove("VIEWPORT_SOCKET")
            .env_remove("WAYLAND_DISPLAY")
            .output()
            .expect("could not run viewport msg");

        // 1 and a connect failure, not 0 and not 2: the invocation was
        // accepted, the message was built and passed the protocol's own
        // parser, and only the socket was missing.
        if output.status.code() != Some(1) || !stderr(&output).contains("could not connect") {
            refused.push(format!(
                "{}: exit {:?}, {}",
                variant.wire_name,
                output.status.code(),
                stderr(&output).trim()
            ));
        }
    }

    assert!(
        refused.is_empty(),
        "{} of {} request types are not sendable through -t:\n{}",
        refused.len(),
        variants.len(),
        refused.join("\n")
    );
}

/// `--help` is the only place the message types are listed for a terminal, so a
/// type missing from it is a type nobody finds.
#[test]
fn help_lists_every_request_type() {
    let output = Command::new(env!("CARGO_BIN_EXE_viewport"))
        .args(["msg", "--help"])
        .output()
        .expect("could not run viewport msg --help");
    assert!(output.status.success(), "{}", stderr(&output));

    let text = String::from_utf8_lossy(&output.stdout);
    let missing: Vec<&str> = viewport_ipc::schema::request_variants()
        .iter()
        .map(|variant| variant.wire_name)
        .filter(|name| !text.contains(name))
        .collect();
    assert!(missing.is_empty(), "not in `msg --help`: {missing:?}");
}

/// Two queries are answered with an event that arrives unasked-for, and the
/// CLI used to send them and print nothing.
#[test]
fn the_history_queries_print_what_they_are_answered_with() {
    let compositor = Compositor::for_msg("history-queries");

    let output = compositor.msg(&["-t", "clipboard.query"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let printed = lines(&output);
    assert_eq!(printed[0]["type"], "clipboard.history", "{printed:?}");

    let output = compositor.msg(&["-t", "notification.list"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let printed = lines(&output);
    assert_eq!(printed[0]["type"], "notification.history", "{printed:?}");
}
