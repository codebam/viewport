// SPDX-License-Identifier: GPL-3.0-or-later
//
// `viewport msg` — the control socket, from a shell prompt.
//
// The socket is newline-delimited JSON, and every client for it so far has
// been written out by hand: scripts/quit.sh opens a python here-doc to send
// four words. This is the same protocol with the message named rather than
// spelled, in the shape swaymsg uses — the type, then the body:
//
//   viewport msg -t view.focus --id 12
//   viewport msg -t output.query
//   viewport msg -t subscribe view.focused
//
// It is a subcommand of the compositor rather than a binary beside it because
// the two are then the same build by construction. A protocol that grew a
// field cannot be spoken to by a client from the previous release, and a
// second binary is a second thing for every packaging to install and keep in
// step.
//
// Nothing here touches Smithay or a Wayland connection: `main` hands over
// before the compositor is built, so this runs in a session that already has
// one — which is the only session where there is anything to talk to.

use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

mod socket;
mod table;

use socket::{authenticate_peer, discover, validate_socket, Discovered};
use table::{ARRAY_FIELDS, STRING_FIELDS, TYPES};

/// How long to wait for the answer to a query before giving up.
const DEFAULT_TIMEOUT: f64 = 2.0;

/// After a query's first answer, how long a silence means the rest of it has
/// arrived.
///
/// `view.query` now ends its reply with `viewport.snapshot.complete`, which
/// the CLI consumes instead of waiting; a compositor from before that message
/// existed still answers with a `config` and one `view.added` per window and
/// says nothing to mark the end, so the fallback end is a gap. Long enough to
/// cover the compositor drawing a frame between two of them, short enough not
/// to be felt at a prompt.
const IDLE: Duration = Duration::from_millis(250);
/// Sent behind a message that has no reply, to find out whether it was taken.
///
/// A rejected message comes back as an `error` event to the client that sent
/// it and an accepted one comes back as nothing at all, so the only way to
/// tell the two apart without a clock is to ask a question afterwards and see
/// which arrives first.
///
/// A type the compositor does not know is that question. It is answered at
/// once, on this connection alone, and — being refused before dispatch — it is
/// the only round trip that genuinely runs nothing. `output.query` used to be
/// it and was not inert: it re-announces the whole layout, resizes the shell,
/// re-syncs the shell processes and the wallpaper, and broadcasts an
/// `output.layout` to every subscriber. A script sending a hundred no-reply
/// messages made the compositor do all of that a hundred times.
const BARRIER: &str = "{\"type\":\"viewport.msg.barrier\"}\n";

/// The event that ends a `view.query` snapshot (`viewport.snapshot.complete`).
/// `Reply::Until` stops on it without printing it, so the CLI's view.query
/// output stays the config and window events it always was, and it no longer
/// waits out the idle gap for the end.
const SNAPSHOT_COMPLETE: &str = "viewport.snapshot.complete";

/// The `context` of the error the barrier comes back as, which is the type
/// name it was sent with (`ParseError::context`). What tells the barrier's own
/// refusal apart from the refusal of the message in front of it.
const BARRIER_CONTEXT: &str = "viewport.msg.barrier";

const USAGE: &str = "\
usage: viewport msg [options] -t TYPE [--field value]...
       viewport msg [options] -t subscribe [event]...

Speaks the control socket of a running compositor: one JSON message, then
whatever it answers with.

Options:
  -t, --type TYPE     the message to send, or `subscribe` to watch events
      --socket PATH   the socket to use. Otherwise $VIEWPORT_SOCKET, then
                      $XDG_RUNTIME_DIR/viewport-$WAYLAND_DISPLAY.sock, then
                      the newest 0600 viewport-*.sock there. Every path must
                      be this user's socket; no /tmp fallback.
      --timeout SECS  how long to wait for a reply (default 2; 0 waits)
      --pretty        indent the JSON that comes back
      --json          print the whole reply as one JSON object
                      ({\"type\":\"reply\",\"sent\":...,\"events\":[...]}), and a
                      failure as one too ({\"type\":\"error\",...}), on stdout,
                      exiting 1 — 2 for a usage mistake. Nothing else is
                      printed in this mode.
      --raw JSON      send this object verbatim, instead of -t and its fields
  -h, --help          this
";

const EXAMPLES: &str = "\
Examples:
  viewport msg -t view.focus --id 12
  viewport msg -t view.query --pretty
  viewport msg -t output.query --json | jq -r '.events[0].outputs[0].name'
  viewport msg -t shell.command --command output.focus --args right
  viewport msg -t output.configure --name DP-1 --mode.width 2560 --mode.height 1440
  viewport msg -t subscribe view.focused view.removed
  viewport msg -t quit

Values are read as JSON where they parse as one and as text where they do not,
so --id 12 is a number, --name DP-1 is a string, and --enabled false is a
boolean. The fields the protocol types as text stay text whatever they look
like. A flag with no value is true: --floating.
";

/// `viewport msg`, from `main`. Returns the process's exit status.
pub fn main(args: &[String]) -> i32 {
    let invocation = match parse_args(args) {
        Ok(Some(invocation)) => invocation,
        // `--help`, which is not a failure.
        Ok(None) => return 0,
        Err(complaint) => {
            // A usage mistake by a caller that asked for `--json` still gets
            // the one object it asked to parse: a refusal printed as prose
            // on stdout's stream would be the one answer that stream cannot
            // read, which is the failure the flag exists to prevent. The
            // exit stays 2, so such callers tell a mistake they typed from
            // a reply that failed, exactly as without the flag.
            let shape = json_shape(args);
            if let Some((pretty, sent)) = shape {
                let object = json!({
                    "type": "error",
                    "sent": sent,
                    "message": complaint,
                    "events": [],
                });
                let _ = print_json_object(&object, pretty);
                return 2;
            }
            eprintln!("viewport msg: {complaint}");
            eprintln!("try `viewport msg --help`");
            return 2;
        }
    };

    // What was sent and how it comes back is decided here rather than in
    // `run`, because `--json` is a promise about the shape of stdout over the
    // whole run — a failure included.
    let json = invocation.json;
    let pretty = invocation.pretty;
    let sent = invocation.sent.clone();
    let mut printed = Printer::new(json, pretty);

    let outcome = run(invocation, &mut printed);

    if json {
        // One object, whatever happened: a refusal printed as prose would be
        // the one answer a caller's parser could not read, and it would put a
        // second kind of thing on the stream the contract is about.
        let object = match &outcome {
            Ok(()) => json!({
                "type": "reply",
                "sent": sent,
                "events": printed.events,
            }),
            Err(complaint) => json!({
                "type": "error",
                "sent": sent,
                "message": complaint,
                // Whatever already arrived is part of the answer: a query
                // that collected some events and was then refused or timed
                // out does not stop having them because the rest failed.
                "events": printed.events,
            }),
        };
        return match print_json_object(&object, pretty) {
            Ok(()) => i32::from(outcome.is_err()),
            Err(e) => {
                eprintln!("viewport msg: could not print the reply: {e}");
                1
            }
        };
    }

    match outcome {
        Ok(()) => 0,
        Err(complaint) => {
            eprintln!("viewport msg: {complaint}");
            1
        }
    }
}

/// Print one `--json` object to stdout, indented when `--pretty` was given.
fn print_json_object(object: &Value, pretty: bool) -> Result<(), serde_json::Error> {
    let text = if pretty {
        serde_json::to_string_pretty(object)
    } else {
        serde_json::to_string(object)
    }?;
    println!("{text}");
    // A line at a time, for the same reason `print_event` flushes: a pipe
    // would hold the answer until the buffer filled.
    let _ = std::io::stdout().flush();
    Ok(())
}

/// The `--json` shape an invocation that failed to parse was reaching for:
/// `(pretty, sent)`, `None` when `--json` was never given.
///
/// `parse_args` returns nothing on a mistake, so this re-reads the argv for
/// the three things the error object names and stops: the flag itself, its
/// `--pretty` sibling, and the type `-t` named. It is a scan, not a parse —
/// it takes no values, validates nothing, and never throws: the first `-t`
/// (or `--type`) wins whether the line was otherwise sound or not, a `=`-joined
/// spelling counts, and a `--raw` names its type from the object it carries,
/// read only far enough to find that string. Anything it cannot find is
/// `null` in the object, so a caller parsing stdout still gets one object
/// whatever was wrong with the line.
fn json_shape(args: &[String]) -> Option<(bool, Option<String>)> {
    let mut json = false;
    let mut pretty = false;
    let mut sent: Option<String> = None;
    let mut at = 0;
    while at < args.len() {
        let arg = args[at].as_str();
        at += 1;
        let (name, joined) = match arg.split_once('=') {
            Some((name, value)) => (name, Some(value.to_owned())),
            None => (arg, None),
        };
        match name {
            "--json" => json = true,
            "--pretty" => pretty = true,
            "-t" | "--type" if sent.is_none() => {
                // The value is the next argument, or the `=`-joined one.
                // Neither is taken when it looks like another flag, which
                // is `parse_args`' own rule for a missing value.
                sent =
                    joined.or_else(|| args.get(at).filter(|next| !next.starts_with("--")).cloned());
            }
            "--raw" if sent.is_none() => {
                let raw =
                    joined.or_else(|| args.get(at).filter(|next| !next.starts_with("--")).cloned());
                if let Some(raw) = raw {
                    sent = serde_json::from_str::<Value>(&raw)
                        .ok()
                        .and_then(|message| {
                            message
                                .get("type")
                                .and_then(Value::as_str)
                                .map(str::to_owned)
                        });
                }
            }
            _ => {}
        }
    }
    json.then_some((pretty, sent))
}

struct Invocation {
    /// The message to send, already valid. `None` for `subscribe`, which sends
    /// nothing.
    message: Option<String>,
    /// The event types to print, empty for all of them. Only for `subscribe`.
    watching: Vec<String>,
    reply: Reply,
    socket: Option<PathBuf>,
    timeout: Option<Duration>,
    pretty: bool,
    /// Print the reply as one object instead of a line per event. See
    /// [`Printer`].
    json: bool,
    /// The type that was sent (or `subscribe`), which the `--json` object
    /// names so a reader knows which question the answer belongs to.
    sent: String,
}

/// What to wait for once the message has gone out.
enum Reply {
    /// Nothing answers this one; a refusal is read out from behind a
    /// [`BARRIER`].
    None,
    /// One event of this type, and then done.
    First(&'static str),
    /// Every event of these types, until a silence says there are no more.
    Until(&'static [&'static str]),
    /// Everything, forever.
    Stream,
}

/// What a given message is answered with (`crate::apply`).
fn reply_for(kind: &str) -> Reply {
    match kind {
        "output.query" => Reply::First("output.layout"),
        // The one config setter that answers. The others change something the
        // shell then draws; this one writes a file, and "did it work" is a
        // question with two answers rather than a thing that becomes visible.
        "config.save" => Reply::First("config.saved"),
        "session.query" => Reply::First("session.restore"),
        "session.lock.query" => Reply::First("session.lock.state"),
        "view.query" => Reply::Until(&["config", "view.added"]),
        "launcher.query" => Reply::First("launcher.list"),
        // Both are answered with an event rather than a reply, and both are
        // the private events the CLI is trusted to read. Without these the
        // `Reply::None` loop skipped everything that was not an error — so
        // the two queries printed nothing and exited 0, which reads as an
        // empty clipboard and an empty notification centre.
        "clipboard.query" => Reply::First("clipboard.history"),
        "notification.list" => Reply::First("notification.history"),
        "extensions.query" => Reply::First("extensions.list"),
        "extensions.reload" => Reply::First("extensions.changed"),
        _ => Reply::None,
    }
}

fn parse_args(args: &[String]) -> Result<Option<Invocation>, String> {
    let mut kind: Option<String> = None;
    let mut raw: Option<String> = None;
    let mut socket: Option<PathBuf> = None;
    let mut timeout = Some(Duration::from_secs_f64(DEFAULT_TIMEOUT));
    let mut pretty = false;
    let mut json = false;
    // Named but not yet typed: which fields are strings depends on which
    // message type `-t` selects, and `-t` can come after them.
    let mut given: Vec<(String, Option<String>)> = Vec::new();
    let mut positional: Vec<String> = Vec::new();

    let mut at = 0;
    while at < args.len() {
        let arg = args[at].as_str();
        at += 1;

        if arg == "-h" || arg == "--help" {
            print_help();
            return Ok(None);
        }

        // `--name=value` and `--name value` both, because both are what people
        // type and the compositor's own flags take both.
        let (name, joined) = match arg.split_once('=') {
            Some((name, value)) => (name, Some(value.to_owned())),
            None => (arg, None),
        };

        // The value of the flag being read, from `=` or from the next
        // argument. A flag at the end of the line, or one followed by another
        // flag, has none — which for a body field means `true` and for our own
        // options is a mistake.
        let mut value = || -> Option<String> {
            if let Some(joined) = joined.clone() {
                return Some(joined);
            }
            let next = args.get(at)?;
            if next.starts_with("--") {
                return None;
            }
            at += 1;
            Some(next.clone())
        };

        match name {
            "-t" | "--type" => {
                let given = value().ok_or("-t needs a message type")?;
                if kind.replace(given).is_some() {
                    return Err("-t was given twice".into());
                }
            }
            "--socket" => {
                socket = Some(PathBuf::from(value().ok_or("--socket needs a path")?));
            }
            "--timeout" => {
                let given = value().ok_or("--timeout needs a number of seconds")?;
                let seconds = given
                    .parse::<f64>()
                    .map_err(|_| format!("--timeout is not a number: {given}"))?;
                // Convert via `try_from_secs_f64` rather than comparing against
                // `Duration::MAX.as_secs_f64()`: the float rounds up to 2^64,
                // which passes `<=` and then panics inside `from_secs_f64`.
                let parsed = Duration::try_from_secs_f64(seconds)
                    .map_err(|_| format!("--timeout is not a length of time: {given}"))?;
                timeout = (!parsed.is_zero()).then_some(parsed);
            }
            "--pretty" => pretty = true,
            "--json" => json = true,
            "--raw" => {
                raw = Some(value().ok_or("--raw needs a JSON object")?);
            }
            _ if name.starts_with("--") => {
                let field = &name[2..];
                if field.is_empty() {
                    return Err("`--` is not a field".into());
                }
                given.push((field.to_owned(), value()));
            }
            _ if name.starts_with('-') && name.len() > 1 => {
                return Err(format!("unknown option {name}"));
            }
            _ => positional.push(arg.to_owned()),
        }
    }

    if let Some(raw) = raw {
        if kind.is_some() || !given.is_empty() {
            return Err("--raw is the whole message; -t and fields cannot be given with it".into());
        }
        let message: Value = serde_json::from_str(&raw).map_err(|e| format!("--raw: {e}"))?;
        let kind = message
            .get("type")
            .and_then(Value::as_str)
            .ok_or("--raw: the object needs a string `type`")?
            .to_owned();
        let compact = message.to_string();
        // Through the compositor's own parser, so a message it would refuse is
        // refused here instead — where the complaint arrives on the terminal
        // that typed it. Serialised compactly so pretty-printed multi-line JSON
        // is not split across frames on the newline-delimited control socket.
        viewport_ipc::parse(compact.as_bytes()).map_err(|e| e.to_string())?;
        return Ok(Some(Invocation {
            message: Some(compact),
            watching: Vec::new(),
            reply: reply_for(&kind),
            socket,
            timeout,
            pretty,
            json,
            sent: kind,
        }));
    }

    let kind = match kind {
        Some(kind) => kind,
        // A message named without `-t` is what anyone who knows the protocol
        // and not this program types first.
        None => {
            let named = positional
                .first()
                .filter(|word| {
                    *word == "subscribe" || TYPES.iter().any(|entry| entry.name == **word)
                })
                .map(|word| format!(": did you mean `-t {word}`?"))
                .unwrap_or_default();
            return Err(format!("no message: -t is what says which one{named}"));
        }
    };

    if kind == "subscribe" {
        if !given.is_empty() {
            return Err("subscribe takes event names, not fields".into());
        }
        // A stream has no last event, so there is no one object to print at the
        // end of it. Saying so here is better than collecting an unbounded
        // watcher into memory and never printing it.
        if json {
            return Err("--json is for a reply: subscribe prints each event as it arrives".into());
        }
        return Ok(Some(Invocation {
            message: None,
            watching: positional,
            reply: Reply::Stream,
            socket,
            timeout,
            pretty,
            // Refused above; a stream is never one object.
            json: false,
            sent: "subscribe".into(),
        }));
    }

    if let Some(unexpected) = positional.first() {
        return Err(format!(
            "unexpected argument `{unexpected}`: fields are named, as --{unexpected}"
        ));
    }

    let Some(entry) = TYPES.iter().find(|entry| entry.name == kind) else {
        return Err(format!(
            "unknown message type `{kind}`. `viewport msg --help` lists them"
        ));
    };

    // Type each raw field value now that `entry` is known, so per-type string
    // fields (such as `session.unlock --password` or `tray.* --id`) never pass
    // through `serde_json::from_str` and cannot be mangled by JSON parsing.
    let given: Vec<(String, Value)> = given
        .into_iter()
        .map(|(field, text)| {
            let value = match text {
                Some(text) => literal(&field, &text, entry.strings),
                // `--floating`, with nothing after it.
                None => Value::Bool(true),
            };
            (field, value)
        })
        .collect();

    // Against the names as they were typed, not against the object they build:
    // `--mode.width` is a field of this message and `mode` is not a name
    // anybody wrote.
    let mut body = Map::new();
    for (field, value) in given {
        let known = entry
            .fields
            .iter()
            .any(|allowed| match allowed.strip_suffix('*') {
                Some(prefix) => field.starts_with(prefix),
                None => *allowed == field,
            });
        if !known {
            return Err(match entry.fields {
                [] => format!("{kind} takes no fields, and was given --{field}"),
                fields => format!(
                    "{kind} has no field `{field}`. It takes: {}",
                    fields.join(", ")
                ),
            });
        }
        insert(&mut body, &field, value)?;
    }

    body.insert("type".into(), Value::String(kind.clone()));
    let message = Value::Object(body).to_string();
    viewport_ipc::parse(message.as_bytes()).map_err(|e| e.to_string())?;

    Ok(Some(Invocation {
        message: Some(message),
        watching: Vec::new(),
        reply: reply_for(&kind),
        socket,
        timeout,
        pretty,
        json,
        sent: kind,
    }))
}

/// A field's value: JSON where it is JSON, text where it is not.
///
/// `--id 12` is the number, `--name DP-1` is the string, `--enabled false` is
/// the boolean — which is what the protocol wants in each case and what anyone
/// would write. The fields the protocol types as a string are exempt, so that
/// an output called `2` stays its name and a saved session stays a document.
fn literal(field: &str, text: &str, extra_strings: &[&str]) -> Value {
    let leaf = field.rsplit('.').next().unwrap_or(field);
    if STRING_FIELDS.contains(&leaf) || extra_strings.contains(&leaf) {
        return Value::String(text.to_owned());
    }
    serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_owned()))
}

/// Put one `--field` into the message, building the objects a dotted name
/// implies.
fn insert(body: &mut Map<String, Value>, field: &str, value: Value) -> Result<(), String> {
    let mut object = body;
    let mut segments = field.split('.').peekable();

    while let Some(segment) = segments.next() {
        if segments.peek().is_some() {
            let nested = object
                .entry(segment.to_owned())
                .or_insert_with(|| Value::Object(Map::new()));
            object = nested
                .as_object_mut()
                .ok_or_else(|| format!("--{field} and --{segment} cannot both be given"))?;
            continue;
        }

        // A list field collects, so `--args a --args b` is both of them and
        // `--args a` alone is still a list.
        if ARRAY_FIELDS.contains(&segment) {
            match object
                .entry(segment.to_owned())
                .or_insert_with(|| Value::Array(Vec::new()))
            {
                // A value that is already a list is the list, not one item of
                // one: `--rects '[{...}]'` is the documented spelling, and
                // wrapping it again sent `[[{...}]]` — a message the compositor
                // refuses, from the line its own help tells the user to type.
                Value::Array(items) => match value {
                    Value::Array(given) => items.extend(given),
                    value => items.push(value),
                },
                _ => return Err(format!("--{field} was already given as something else")),
            }
            return Ok(());
        }

        if object.insert(segment.to_owned(), value).is_some() {
            return Err(format!("--{field} was given twice"));
        }
        return Ok(());
    }

    Ok(())
}

fn print_help() {
    print!("{USAGE}");
    println!();
    println!("Message types:");
    for entry in TYPES {
        if entry.hint.is_empty() {
            println!("  {}", entry.name);
        } else {
            println!("  {:<20} {}", entry.name, entry.hint);
        }
    }
    println!();
    print!("{EXAMPLES}");
}

fn run(invocation: Invocation, printed: &mut Printer) -> Result<(), String> {
    let (path, peer_unproven) = match invocation.socket {
        Some(path) => {
            // `--socket` stays the explicit override, but it names a socket
            // the same way discovery does; an override is not a reason to
            // connect to a symlink or a world-writable node. The error is
            // phrased like the connect failure it stands in for, so the user
            // sees one message about the path rather than a bare metadata
            // complaint.
            validate_socket(&path)
                .map_err(|detail| format!("could not connect to {}: {detail}", path.display()))?;
            (path, false)
        }
        None => match discover()? {
            Discovered::Named(path) => (path, false),
            Discovered::Newest(path) => (path, true),
        },
    };

    let stream = UnixStream::connect(&path)
        .map_err(|e| format!("could not connect to {}: {e}", path.display()))?;
    // Before the first byte, and only for the fallback: `$VIEWPORT_SOCKET`
    // and the display name name the compositor the session chose, but the
    // newest socket is only the newest by mtime — an impostor's would be
    // fresher — and what would flow to it is plaintext, a `session.unlock`
    // password included. See [`authenticate_peer`].
    if peer_unproven {
        authenticate_peer(&stream)?;
    }
    let mut reader = BufReader::new(
        stream
            .try_clone()
            .map_err(|e| format!("could not read from {}: {e}", path.display()))?,
    );

    if let Some(message) = &invocation.message {
        (&stream)
            .write_all(format!("{message}\n").as_bytes())
            .map_err(|e| format!("could not send to {}: {e}", path.display()))?;
    }

    // A duration the clock cannot hold is no deadline at all: `Instant` has a
    // range of its own, and adding a timeout past it panicked where the
    // validation above never reaches. A wait that long is a way of saying
    // "forever", and forever already has a spelling here.
    let deadline = invocation
        .timeout
        .and_then(|timeout| Instant::now().checked_add(timeout));
    // The line being read, which outlives any one read: a timeout can land in
    // the middle of one. See `read_event`.
    let mut partial = String::new();

    match invocation.reply {
        Reply::Stream => {
            // No deadline: watching is the whole job, and it ends when the
            // compositor does or the terminal is closed.
            stream.set_read_timeout(None).ok();
            loop {
                match read_event(&mut reader, &mut partial)? {
                    Incoming::Event(event) => {
                        let kind = kind_of(&event);
                        if invocation.watching.is_empty()
                            || invocation.watching.iter().any(|want| want == kind)
                        {
                            printed.event(&event);
                        }
                    }
                    Incoming::Timeout => continue,
                    Incoming::Eof => return Ok(()),
                }
            }
        }

        Reply::None => {
            // Nothing comes back but a refusal, and waiting a while for one
            // that may never come is a guess: too short and a busy compositor
            // reports success for a message it threw away, too long and every
            // send costs the wait. So the wait is for something that does
            // answer, sent behind it.
            //
            // The compositor reads and dispatches a connection's messages in
            // the order they arrive, and answers them on the same buffer, so
            // the barrier's own refusal here is proof that the message before
            // it has already been handled — and an `error` read on the way to
            // it is that message's own.
            //
            // Which leaves the barrier's silence as the one answer this
            // branch cannot call success. It says the message was sent and
            // nothing else: the compositor may have been wedged, or may have
            // been working on the message in front of the barrier, and the
            // message may or may not have been taken. Exiting 0 there is the
            // same lie as exiting 0 for a read error — `--timeout` is how a
            // caller waits longer for the answer, not how the answer is
            // assumed.
            let unconfirmed = || {
                format!(
                    "{} was sent, but nothing came back to confirm it in time: \
                     it may not have been taken",
                    invocation.sent
                )
            };
            let _ = (&stream).write_all(BARRIER.as_bytes());
            loop {
                if !arm(&stream, deadline.unwrap_or_else(forever))? {
                    return Err(unconfirmed());
                }
                match read_event(&mut reader, &mut partial) {
                    Ok(Incoming::Event(event)) => match kind_of(&event) {
                        "error" if context_of(&event) == BARRIER_CONTEXT => return Ok(()),
                        "error" => return Err(complaint(&event)),
                        _ => continue,
                    },
                    // The compositor going away is what `quit` asked for, and
                    // a socket that ends after the message was handed to it is
                    // not a failure either.
                    Ok(Incoming::Eof) => return Ok(()),
                    // A silence, though, is not an answer: nothing here says
                    // the message was taken.
                    Ok(Incoming::Timeout) => return Err(unconfirmed()),
                    Err(e) => return Err(e),
                }
            }
        }

        Reply::First(wanted) => loop {
            if !arm(&stream, deadline.unwrap_or_else(forever))? {
                return Err(format!("nothing answered with {wanted} in time"));
            }
            match read_event(&mut reader, &mut partial)? {
                Incoming::Event(event) => match kind_of(&event) {
                    kind if kind == wanted => {
                        printed.event(&event);
                        return Ok(());
                    }
                    "error" => return Err(complaint(&event)),
                    _ => continue,
                },
                Incoming::Timeout => return Err(format!("nothing answered with {wanted} in time")),
                Incoming::Eof => return Err("the compositor closed the connection".into()),
            }
        },

        Reply::Until(wanted) => {
            let mut seen = false;
            let ran_out = || format!("nothing answered with {} in time", wanted.join(" or "));
            loop {
                // Before the first answer the wait is the timeout; after it, a
                // gap is the end of the answer — there is no message that
                // marks one.
                let until = match (seen, deadline) {
                    (true, _) => Instant::now() + IDLE,
                    (false, Some(deadline)) => deadline,
                    (false, None) => forever(),
                };
                if !arm(&stream, until)? {
                    return if seen { Ok(()) } else { Err(ran_out()) };
                }
                match read_event(&mut reader, &mut partial)? {
                    Incoming::Event(event) => match kind_of(&event) {
                        "error" => return Err(complaint(&event)),
                        // The snapshot terminator ends the answer; it is not
                        // printed, so `viewport msg -t view.query` keeps
                        // emitting only its config and window events.
                        SNAPSHOT_COMPLETE => return Ok(()),
                        kind if wanted.contains(&kind) => {
                            seen = true;
                            printed.event(&event);
                        }
                        _ => continue,
                    },
                    Incoming::Timeout | Incoming::Eof if seen => return Ok(()),
                    Incoming::Timeout => return Err(ran_out()),
                    Incoming::Eof => return Err("the compositor closed the connection".into()),
                }
            }
        }
    }
}

/// Long enough to be no limit at all, for `--timeout 0`. A duration rather
/// than an `Option` threaded through every branch.
fn forever() -> Instant {
    Instant::now() + Duration::from_secs(86_400)
}

/// Set the socket's read timeout so the next read stops at `until`. `false`
/// means it has already passed.
///
/// The socket's own timeout rather than poll(2), because the reader is
/// buffered: a line already in the buffer is returned without a syscall, and
/// this only decides how long the read that refills it may block.
fn arm(stream: &UnixStream, until: Instant) -> Result<bool, String> {
    let left = until.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Ok(false);
    }
    stream
        .set_read_timeout(Some(left))
        .map_err(|e| format!("could not set a read timeout: {e}"))?;
    Ok(true)
}

#[derive(Debug)]
enum Incoming {
    Event(Value),
    /// The read timeout arrived first. What that means is the caller's: for a
    /// query it is a failure, for the tail of one it is the end.
    Timeout,
    /// The compositor closed the socket, or stopped.
    Eof,
}

/// Read one event, keeping whatever a timeout interrupted.
///
/// `partial` is the caller's, and is why: `read_line` consumes as it reads, so
/// a read timeout that lands mid-line has already taken those bytes out of the
/// socket. Dropping the string here threw them away, and the next read then
/// began in the middle of a message — an `output.layout` split across two
/// reads came back truncated, or made the read after it unparseable. So the
/// half line stays in the caller's buffer and the next read finishes it.
fn read_event(
    reader: &mut BufReader<UnixStream>,
    partial: &mut String,
) -> Result<Incoming, String> {
    read_event_within(reader, partial, MAX_LINE)
}

/// The most one compositor line may occupy before the peer is treated as
/// something other than the compositor.
///
/// The compositor drops a client whose unsent backlog passes 64 MiB
/// (`ipc.rs` `HARD_BACKLOG`), so a line larger than that cannot be delivered
/// whole by a healthy one, and the shell bridge bounds the same read at the
/// same size (`crates/viewport-shell-bridge/src/lib.rs`, `MAX_LINE`). Here it
/// is the reader's own accumulator that needs the bound: `partial` survives a
/// read timeout by design, so a peer that dribbles one line across timeouts
/// grew this process for as long as it kept writing.
const MAX_LINE: usize = 64 << 20;

/// Read one event, with the line accumulator bounded at `max` bytes.
fn read_event_within(
    reader: &mut impl BufRead,
    partial: &mut String,
    max: usize,
) -> Result<Incoming, String> {
    loop {
        // `read_line` appends, so what it may still take is what is left of
        // the bound — plus the newline that may end the line on its last
        // allowed byte. A timeout that left `partial` half full leaves that
        // much less room, which is the point: the half line survives the
        // timeout, so the bound has to survive with it.
        let room = max + 1 - partial.len();
        match reader.by_ref().take(room as u64).read_line(partial) {
            Ok(0) => return Ok(Incoming::Eof),
            Ok(_) => {
                // A read that filled the bound and still has no newline is a
                // line this process is not willing to hold: the whole point of
                // the `take` is that the rest of it is never read, so there is
                // nothing to parse and no way to finish the line later.
                //
                // A short read with no newline is not that — it is the peer
                // closing mid-line, which every reader of this socket has
                // always parsed as a line, and still does.
                if !partial.ends_with('\n') && partial.len() > max {
                    return Err(format!(
                        "the compositor sent a line longer than {max} bytes"
                    ));
                }
                let line = std::mem::take(partial);
                let line = line.trim();
                // The compositor writes one message per line, but a blank line
                // is ignored rather than refused everywhere else in this
                // protocol and is ignored here too.
                if line.is_empty() {
                    continue;
                }
                return serde_json::from_str(line)
                    .map(Incoming::Event)
                    .map_err(|e| format!("the compositor sent something unreadable: {e}"));
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::TimedOut => {
                return Ok(Incoming::Timeout)
            }
            Err(e) => return Err(format!("could not read from the socket: {e}")),
        }
    }
}

fn kind_of(event: &Value) -> &str {
    event.get("type").and_then(Value::as_str).unwrap_or("")
}

/// What an `error` event was refused against: the message's own type, or
/// `ipc` for anything that failed before there was a type to name.
fn context_of(event: &Value) -> &str {
    event
        .get("context")
        .and_then(Value::as_str)
        .unwrap_or("ipc")
}

/// An `error` event, as the line to print.
fn complaint(event: &Value) -> String {
    let context = context_of(event);
    let message = event
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("refused, with no reason given");
    format!("{context}: {message}")
}

/// Where an answer goes.
///
/// Without `--json` an event is printed the moment it arrives, one line each,
/// because a `subscribe` is watched live and a query may answer with several
/// messages. With `--json` the events are collected instead and printed by
/// `main` as one object at the end, so that a caller gets one thing to parse
/// whatever the reply turned out to be — nothing is written here, and the
/// promise about stdout holds even for the failures that never reach it.
///
/// A stream never reaches this in `--json` mode: `parse_args` refuses
/// `subscribe --json`, because a watcher has no last event to close an object
/// on.
struct Printer {
    json: bool,
    pretty: bool,
    events: Vec<Value>,
}

impl Printer {
    fn new(json: bool, pretty: bool) -> Self {
        Self {
            json,
            pretty,
            events: Vec::new(),
        }
    }

    fn event(&mut self, event: &Value) {
        if self.json {
            self.events.push(event.clone());
        } else {
            print_event(event, self.pretty);
        }
    }
}

fn print_event(event: &Value, pretty: bool) {
    let text = if pretty {
        serde_json::to_string_pretty(event)
    } else {
        serde_json::to_string(event)
    };
    if let Ok(text) = text {
        println!("{text}");
        // A line at a time: `subscribe` is watched live, and a pipe buffers by
        // the block otherwise — which shows nothing until something goes
        // wrong and the buffer is lost.
        let _ = std::io::stdout().flush();
    }
}

#[cfg(test)]
mod tests;
