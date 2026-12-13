// SPDX-License-Identifier: MIT
//
// The JSON protocol between the Viewport compositor and its web shell.
//
// This crate is deliberately free of any dependency on Smithay, Servo or a
// Wayland connection. The protocol is the fixed contract that `data/shell/*.js`
// was written against and that tests/shell.test.js exercises, so it needs to
// stay testable without a compositor to run it in.
//
// Ports src/ipc.c.

pub mod event;
pub mod geometry;
pub mod js;
pub mod request;
pub mod schema;

pub use event::{CastSource, Event, ExtensionSlot, GestureKind, ShellExtension, ShortcutRow};
pub use geometry::{Box, PartialBox, Transform};
pub use request::{GestureCaptureSpec, Request};

/// A message the compositor refused, in the shape the C build reports it.
///
/// These are not internal errors — each one is delivered back over IPC as an
/// [`Event::Error`], to the client that caused it where there is one and
/// broadcast otherwise.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ParseError {
    /// The bytes were not JSON. `message` is the parser's own complaint.
    #[error("malformed IPC message: {message}")]
    Malformed { message: String },

    /// Valid JSON, but an array, a string, a number — anything but an object.
    #[error("JSON root is not an object")]
    NotAnObject,

    /// Absent, or present and not a string.
    ///
    /// The C build guards this explicitly because it once did not: `{"type":5}`,
    /// `{"type":null}`, `{"type":{}}` and `{"type":true}` all satisfied a
    /// `json_object_has_member()` gate and then reached a `strcmp()` on the NULL
    /// the getter handed back — a page one `postMessage()` away from killing
    /// the compositor and every window it held (`src/ipc.c:1476`).
    #[error("missing or non-string 'type'")]
    MissingType,

    /// A well-formed message naming a type with no handler.
    #[error("unknown IPC message type '{name}'")]
    UnknownType { name: String },

    /// The type is known but the body did not fit it.
    #[error("{name}: {message}")]
    BadBody { name: String, message: String },
}

impl ParseError {
    /// The `context` member of the error event this becomes.
    ///
    /// Everything that fails before dispatch is reported against `"ipc"`;
    /// once a type name is known, the error is reported against that name
    /// (`src/ipc.c:1502`).
    pub fn context(&self) -> &str {
        match self {
            Self::Malformed { .. } | Self::NotAnObject | Self::MissingType => "ipc",
            Self::UnknownType { name } | Self::BadBody { name, .. } => name,
        }
    }

    /// The error event to send back.
    pub fn to_event(&self) -> Event {
        Event::Error {
            context: self.context().to_owned(),
            message: self.to_string(),
        }
    }
}

/// Parse one message from the shell.
///
/// A valid message is parsed once, straight into [`Request`]; only when that
/// fails does the staged path below run. That path exists to reproduce the C
/// build's error messages exactly, which is what makes the existing shell
/// tests a usable oracle. A plain `serde_json::from_str::<Request>` error would
/// collapse all four failures into one unrecognisable serde string.
pub fn parse(bytes: &[u8]) -> Result<Request, ParseError> {
    // Fast path: the common case is a valid request, and it can be decoded
    // straight into what dispatch needs. The staged checks below are the
    // error-message oracle, so they can wait for a failure — which is what
    // keeps a successful request from being decoded twice.
    if let Ok(request) = serde_json::from_slice::<Request>(bytes) {
        return Ok(request);
    }

    let value: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|e| ParseError::Malformed {
            message: e.to_string(),
        })?;

    let object = value.as_object().ok_or(ParseError::NotAnObject)?;

    let name = object
        .get("type")
        .and_then(serde_json::Value::as_str)
        .ok_or(ParseError::MissingType)?
        .to_owned();

    // The staged path is the oracle for *why* a message was rejected, so it
    // runs only after the fast path above has already rejected the bytes. From
    // the bytes again rather than from the parsed value. `from_value` would
    // deep-clone the whole document per rejected message — up to the framing
    // cap — purely so the staged checks above could keep it alive long enough
    // to name the type in an error. They only need the name, and that is
    // already owned. Nothing is lost by reading the bytes a second time:
    // `from_slice` reports the line and column of a bad body where
    // `from_value`, which has no positions to point at, reports neither.
    serde_json::from_slice(bytes).map_err(|e| {
        // serde cannot tell "no such variant" from "that variant, malformed",
        // so the dispatch-table membership check has to be its own step.
        if is_known_type(&name) {
            ParseError::BadBody {
                name,
                message: e.to_string(),
            }
        } else {
            ParseError::UnknownType { name }
        }
    })
}

/// Every type this build dispatches: the C table (`src/ipc.c:1415`) and the
/// requests added since.
///
/// The later ones were missing here, and the only thing that reads this list is
/// the error message — so `{"type":"shell.command","args":[2]}` was reported as
/// an unknown message type rather than as the bad body it is, and the sender
/// went looking for a verb the compositor had never heard of.
fn is_known_type(name: &str) -> bool {
    matches!(
        name,
        "view.layout"
            | "view.visible"
            | "view.fullscreen"
            | "view.maximized"
            | "view.minimized"
            | "view.focus"
            | "view.close"
            | "view.opacity"
            | "view.opacity_rule"
            | "view.capture"
            | "view.tearing"
            | "view.blur"
            | "view.idle_inhibit"
            | "view.confine_pointer"
            | "view.anr_resolve"
            | "view.decorations"
            | "view.query"
            | "shell.focus"
            | "shell.overview"
            | "session.save"
            | "session.query"
            | "session.lock"
            | "session.lock.drawn"
            | "session.unlock"
            | "notification.action"
            | "notification.dismiss"
            | "notification.expire"
            | "notification.list"
            | "notification.forget"
            | "tray.activate"
            | "tray.scroll"
            | "clipboard.query"
            | "clipboard.paste"
            | "clipboard.forget"
            | "launcher.query"
            | "launcher.launch"
            | "mpris.control"
            | "ai.login"
            | "power.profile"
            | "power.action"
            | "osk.key"
            | "network.scan"
            | "network.connect"
            | "network.disconnect"
            | "network.radio"
            | "bluetooth.power"
            | "bluetooth.scan"
            | "bluetooth.device"
            | "tray.menu.click"
            | "tray.menu.closed"
            | "tray.menu.key"
            | "output.configure"
            | "output.hdr"
            | "output.confirm"
            | "output.active"
            | "gesture.capture"
            | "output.query"
            | "output.test_add"
            | "output.test_remove"
            | "bind.add"
            | "quit"
            | "background.focus"
            | "screencast.rect"
            | "shell.overlay"
            | "workspace.list"
            | "shell.command"
            | "shell.exec"
            | "status.refresh"
            | "status.volume"
            | "input.pointer"
            | "input.button"
            | "input.key"
            | "input.scroll"
            | "config.gaps"
            | "config.border"
            | "config.wallpaper"
            | "config.wallpaper_options"
            | "config.dark_mode"
            | "config.game_mode"
            | "config.cursor"
            | "config.motion"
            | "config.group"
            | "config.clock"
            | "config.bar"
            | "config.bar_blur"
            | "config.bar_widgets"
            | "config.bar_items"
            | "config.logo"
            | "config.tutorial"
            | "config.tiling_mode"
            | "config.layout"
            | "config.layout_extensions"
            | "config.focus_crosses_outputs"
            | "config.osk"
            | "config.tray"
            | "config.clipboard_history"
            | "config.icon_theme"
            | "config.theme"
            | "config.rules"
            | "config.layer_rules"
            | "config.decorations"
            | "config.workspaces"
            | "config.opacity"
            | "config.idle"
            | "config.lid"
            | "config.keyboard"
            | "config.input"
            | "config.notifications"
            | "config.magnify"
            | "config.save"
            | "output.revert"
            | "extensions.query"
            | "extensions.reload"
            | "config.extensions"
    )
}

/// Serialise one message to the shell.
pub fn to_string(event: &Event) -> Result<String, serde_json::Error> {
    serde_json::to_string(event)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_json_is_reported_against_ipc() {
        let error = parse(b"{ nope").unwrap_err();
        assert_eq!(error.context(), "ipc");
        assert!(matches!(error, ParseError::Malformed { .. }));
    }

    #[test]
    fn a_non_object_root_is_rejected() {
        for raw in [b"[]".as_slice(), b"\"hi\"", b"5", b"null", b"true"] {
            assert_eq!(parse(raw).unwrap_err(), ParseError::NotAnObject);
        }
    }

    #[test]
    fn non_string_type_does_not_reach_dispatch() {
        // The exact shapes that used to crash the compositor.
        for raw in [
            r#"{"type":5}"#,
            r#"{"type":null}"#,
            r#"{"type":{}}"#,
            r#"{"type":true}"#,
            r#"{}"#,
        ] {
            assert_eq!(
                parse(raw.as_bytes()).unwrap_err(),
                ParseError::MissingType,
                "{raw}"
            );
        }
    }

    /// The two lists say the same thing, or a malformed message is reported as
    /// an unknown one.
    ///
    /// `is_known_type` exists to tell "no such variant" from "that variant,
    /// malformed", which serde cannot — so a type missing from it turns a
    /// useful error into a wrong one. Two were missing when this was written.
    #[test]
    fn every_request_type_is_known() {
        let declared = crate::schema::request_variants();
        assert!(
            declared.len() >= 35,
            "the enum was not read properly: {declared:?}"
        );
        for variant in declared {
            assert!(
                is_known_type(variant.wire_name),
                "{} is not in is_known_type",
                variant.wire_name
            );
        }
    }

    #[test]
    fn unknown_type_is_reported_against_itself() {
        let error = parse(br#"{"type":"view.teleport"}"#).unwrap_err();
        assert_eq!(error.context(), "view.teleport");
        assert_eq!(
            error.to_string(),
            "unknown IPC message type 'view.teleport'"
        );
    }

    #[test]
    fn a_known_type_with_a_bad_body_is_not_an_unknown_type() {
        // `id` is required and this one is a string.
        let error = parse(br#"{"type":"view.focus","id":"seven"}"#).unwrap_err();
        assert_eq!(error.context(), "view.focus");
        assert!(matches!(error, ParseError::BadBody { .. }), "{error:?}");
    }

    #[test]
    fn malformed_view_capture_is_a_bad_body_of_a_known_type() {
        for raw in [
            br#"{"type":"view.capture","id":7}"#.as_slice(),
            br#"{"type":"view.capture","id":7,"capture":1}"#,
        ] {
            let error = parse(raw).unwrap_err();
            assert_eq!(error.context(), "view.capture");
            assert!(matches!(error, ParseError::BadBody { .. }), "{error:?}");
        }
    }

    #[test]
    fn a_bad_body_still_says_what_was_wrong_with_it() {
        // Parsed from the original bytes rather than a cloned value, and the
        // complaint keeps the field, the type and the position either way —
        // which is what makes it usable at a prompt.
        let error = parse(br#"{"type":"view.focus","id":"seven"}"#).unwrap_err();
        let ParseError::BadBody { name, message } = &error else {
            panic!("should be a bad body, not {error:?}");
        };
        assert_eq!(name, "view.focus");
        assert!(message.contains("invalid type"), "{message}");
        assert!(message.contains("seven"), "{message}");
    }

    #[test]
    fn a_request_added_after_the_c_build_is_still_a_known_type() {
        // `args` is a list of strings, so this is a bad body — and it used to
        // come back as "unknown IPC message type 'shell.command'", which sent
        // whoever wrote it looking for a message that does exist.
        let error =
            parse(br#"{"type":"shell.command","command":"view.move","args":[2]}"#).unwrap_err();
        assert!(matches!(error, ParseError::BadBody { .. }), "{error:?}");
        assert_eq!(error.context(), "shell.command");
    }

    #[test]
    fn errors_become_error_events() {
        let event = ParseError::NotAnObject.to_event();
        assert_eq!(
            event,
            Event::Error {
                context: "ipc".into(),
                message: "JSON root is not an object".into(),
            }
        );
    }

    #[test]
    fn a_good_message_parses() {
        assert_eq!(
            parse(br#"{"type":"view.close","id":12}"#).unwrap(),
            Request::ViewClose { id: 12 }
        );
    }

    /// The fast path's main customer is `view.layout`, the message the shell
    /// sends for every window on every frame. A full body must still land on
    /// exactly the value the staged path used to produce.
    #[test]
    fn a_valid_full_request_parses_in_one_pass() {
        let raw = br#"{"type":"view.layout","id":3,"x":10,"y":20,"width":800,"height":600,"scale":0.5,"clip":{"height":40},"floating":true}"#;
        assert_eq!(
            parse(raw).unwrap(),
            Request::ViewLayout(request::ViewLayout {
                id: 3,
                box_: geometry::PartialBox {
                    x: Some(10),
                    y: Some(20),
                    width: Some(800),
                    height: Some(600),
                },
                scale: Some(0.5),
                clip: Some(geometry::PartialBox {
                    x: None,
                    y: None,
                    width: None,
                    height: Some(40),
                }),
                frame: None,
                floating: true,
                square: false,
            })
        );
    }

    /// The `| message | payload |` rows of `docs/ipc.md`, keyed by the message
    /// name in the first cell. Prose and the small key tables inside a section
    /// come out with whatever their first cell says, which no message is
    /// named, so they are never looked up.
    ///
    /// A name can have a row in each direction — `session.lock` is one — so
    /// each key keeps its rows and a variant is only checked against them.
    fn documented_rows(doc: &str) -> std::collections::BTreeMap<String, Vec<String>> {
        let mut rows: std::collections::BTreeMap<String, Vec<String>> =
            std::collections::BTreeMap::new();
        for line in doc.lines() {
            let Some(rest) = line.trim().strip_prefix("| `") else {
                continue;
            };
            let Some((name, rest)) = rest.split_once('`') else {
                continue;
            };
            let Some(payload) = rest.trim_start().strip_prefix('|') else {
                continue;
            };
            let payload = payload.strip_suffix('|').unwrap_or(payload);
            rows.entry(name.to_owned())
                .or_default()
                .push(payload.trim().to_owned());
        }
        rows
    }

    /// Whether `row` names `field` as a word, rather than as part of a longer
    /// one. The table writes every name in backticks, so the neighbours are
    /// punctuation, but this keeps `id` from matching the `id` inside `app_id`.
    fn mentions(row: &str, field: &str) -> bool {
        row.match_indices(field).any(|(at, _)| {
            let before = row[..at].chars().next_back();
            let after = row[at + field.len()..].chars().next();
            let boundary = |c: Option<char>| c.is_none_or(|c| !c.is_alphanumeric() && c != '_');
            boundary(before) && boundary(after)
        })
    }

    /// Rows that describe a message in prose rather than listing its members.
    ///
    /// `config` names the members the shell draws and leaves the rest of the
    /// settings to `docs/configuration.md`; every other row is a field list.
    /// Without this the test would demand a second copy of the config
    /// reference inside the message table.
    const SUMMARY_ROWS: &[&str] = &["config"];

    /// The one place an alternative shell can learn what a message carries is
    /// `docs/ipc.md`, so a member added to `Event` or `Request` and not named
    /// there is a member nobody outside this repository can use. This reads
    /// both enums' serde fields and both tables, and treats a row that does not
    /// exist yet as unwritten rather than wrong.
    #[test]
    fn every_documented_message_names_the_fields_it_sends() {
        let doc = include_str!("../../../docs/ipc.md");
        let rows = documented_rows(doc);
        let mut checked = 0;
        let mut missing = Vec::new();
        for variant in crate::schema::event_variants()
            .into_iter()
            .chain(crate::schema::request_variants())
        {
            let message = variant.wire_name;
            let fields = variant.fields;
            if SUMMARY_ROWS.contains(&message) {
                continue;
            }
            let Some(rows) = rows.get(message) else {
                continue;
            };
            checked += 1;
            if rows
                .iter()
                .any(|row| fields.iter().all(|field| mentions(row, &field.name)))
            {
                continue;
            }
            let before = missing.len();
            for field in fields {
                if !rows.iter().any(|row| mentions(row, &field.name)) {
                    missing.push(format!("{message}: {}", field.name));
                }
            }
            if missing.len() == before {
                missing.push(format!("{message}: no single row names them all"));
            }
        }
        assert!(
            checked >= 100,
            "the tables were not read properly: {checked} rows checked"
        );
        assert!(missing.is_empty(), "rows do not name: {missing:?}");
    }

    #[test]
    fn unknown_fields_on_a_valid_request_are_tolerated() {
        assert_eq!(
            parse(br#"{"type":"view.close","id":9,"future_flag":true}"#).unwrap(),
            Request::ViewClose { id: 9 }
        );
    }

    #[test]
    fn to_string_emits_single_line_json() {
        let line = to_string(&Event::Error {
            context: "ipc".into(),
            message: "line1\nline2".into(),
        })
        .unwrap();
        assert!(
            !line.contains('\n'),
            "wire lines must stay single-line: {line}"
        );
        assert!(line.contains("\\n"));
    }
}
