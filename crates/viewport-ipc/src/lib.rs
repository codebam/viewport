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
    // The hot message first: `view.layout` is sent once per window per frame
    // while a layout is moving, and it carries no heap at all — but the tagged
    // enum buffers it twice before the body is read. Reading the tag and then
    // the body directly keeps it off the allocator; every other message, and
    // any layout body this cannot decode, carries on below.
    if let Some(layout) = request::decode_view_layout(bytes) {
        return Ok(Request::ViewLayout(layout));
    }

    // Fast path: the common case is a valid request, and it can be decoded
    // straight into what dispatch needs. The staged checks below are the
    // error-message oracle, so they can wait for a failure — which is what
    // keeps a successful request from being decoded twice.
    //
    // The complaint is kept rather than thrown away: it is the same one a
    // second decode of the bytes would produce, and a rejected message needs
    // it to say what was wrong with its body.
    let body_error = match serde_json::from_slice::<Request>(bytes) {
        Ok(request) => return Ok(request),
        Err(error) => error,
    };

    // A body the request decoder could not even read is not JSON, whatever
    // `type` it claimed — including one nested past the parser's recursion
    // limit, which the name-only scan below walks as an opaque value and would
    // otherwise accept.
    if !matches!(body_error.classify(), serde_json::error::Category::Data) {
        return Err(ParseError::Malformed {
            message: body_error.to_string(),
        });
    }

    // The staged path is the oracle for *why* a message was rejected, so it
    // runs only after the fast path above has already rejected the bytes — and
    // it reads the name alone. Decoding the whole document into a
    // `serde_json::Value` to look one member up cost a full decode, and the
    // memory for it, per refused message, up to the framing cap; nothing but
    // the name is ever reported against.
    let name = type_header(bytes)?;

    // serde cannot tell "no such variant" from "that variant, malformed", so
    // the dispatch-table membership check has to be its own step.
    if is_known_type(&name) {
        Err(ParseError::BadBody {
            name,
            message: truncated_for_echo(body_error.to_string(), MAX_ERROR_MESSAGE_BYTES),
        })
    } else {
        Err(ParseError::UnknownType {
            name: echoed_type_name(name),
        })
    }
}

/// Cap on what a string about to be echoed back at the sender is cut to.
///
/// Every refusal is copied into three places — the stored [`ParseError`], the
/// [`Event::Error`] sent back, and the debug log line — so the bound is
/// applied once, where the value is stored, and all three inherit it. The cut
/// is made on a char boundary and marked with `…`, so the result is always
/// text the shell can parse.
fn truncated_for_echo(mut text: String, max: usize) -> String {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.push('…');
    text
}

/// How much of an unknown type name is echoed back at the sender.
///
/// The name is carried in the error event's `context`, repeated in its
/// message, and written to the debug log on every refusal — so without a
/// cap a 100 KB `type` string (well inside the 1 MiB framing bound) was
/// copied into all three per refused message. 64 bytes keeps every name
/// either side dispatches intact — the longest, `config.focus_crosses_outputs`,
/// is 28 — and everything past it is shown as a char-boundary prefix plus
/// `…`, so the cut can never split a character: the result is always text
/// the shell can parse.
const MAX_TYPE_NAME_BYTES: usize = 64;

fn echoed_type_name(name: String) -> String {
    truncated_for_echo(name, MAX_TYPE_NAME_BYTES)
}

/// How much of a serde complaint about a body is echoed back at the sender.
///
/// The complaint for a `Data` mismatch embeds the offending value —
/// `invalid type: string "aaa…", expected u32` — so a string near the framing
/// ceiling was copied whole into the stored error, the `Event::Error` and the
/// log line, the same echo [`MAX_TYPE_NAME_BYTES`] bounds on the other field
/// of the same error. 512 bytes keeps the whole complaint for any body of
/// ordinary size, and what survives the cut is the prefix: what was wrong,
/// with what.
///
/// `Malformed` needs no cap of its own: it is built only from serde's
/// `Syntax`/`Eof` categories (`parse` sends every `Data` error down the
/// `BadBody` path instead), and those complaints report a line and column,
/// never the input they were reading.
const MAX_ERROR_MESSAGE_BYTES: usize = 512;

/// The `type` member of a message object, and nothing else.
///
/// A refused message is reported against the name it gave, so that one member
/// is all the staged path has to decode; every other member is skipped.
enum TypeHeader {
    /// A JSON object, with the value under `"type"` if it had one.
    Object(Option<TypeName>),
    /// An array, a string, a number, a boolean or null.
    NotAnObject,
}

/// The value under a message's `type` member.
///
/// Only a string names a type, and only the name is ever reported back — so
/// the other shapes (`{"type":5}`, `{"type":{}}`, `{"type":[...]}`) are
/// walked for syntax and dropped. Reading them as a `serde_json::Value` built
/// the whole tree first, up to the framing cap, only to throw it away as "not
/// a string".
enum TypeName {
    /// The value was a JSON string: the name the message gave itself.
    String(String),
    /// Any other valid JSON value.
    Other,
}

impl<'de> serde::Deserialize<'de> for TypeName {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct NameVisitor;

        impl<'de> serde::de::Visitor<'de> for NameVisitor {
            type Value = TypeName;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a message type name")
            }

            fn visit_str<E>(self, name: &str) -> Result<TypeName, E> {
                Ok(TypeName::String(name.to_owned()))
            }

            fn visit_string<E>(self, name: String) -> Result<TypeName, E> {
                Ok(TypeName::String(name))
            }

            // Everything else is walked for syntax, not decoded: a body that
            // is valid JSON but the wrong shape still reports its own `serde`
            // complaint, and a broken one is still malformed.
            fn visit_seq<A>(self, mut seq: A) -> Result<TypeName, A::Error>
            where
                A: serde::de::SeqAccess<'de>,
            {
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(TypeName::Other)
            }

            fn visit_map<A>(self, mut map: A) -> Result<TypeName, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                while map
                    .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                    .is_some()
                {}
                Ok(TypeName::Other)
            }

            fn visit_bool<E>(self, _: bool) -> Result<TypeName, E> {
                Ok(TypeName::Other)
            }

            fn visit_i64<E>(self, _: i64) -> Result<TypeName, E> {
                Ok(TypeName::Other)
            }

            fn visit_u64<E>(self, _: u64) -> Result<TypeName, E> {
                Ok(TypeName::Other)
            }

            fn visit_f64<E>(self, _: f64) -> Result<TypeName, E> {
                Ok(TypeName::Other)
            }

            fn visit_unit<E>(self) -> Result<TypeName, E> {
                Ok(TypeName::Other)
            }
        }

        deserializer.deserialize_any(NameVisitor)
    }
}

impl<'de> serde::Deserialize<'de> for TypeHeader {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct HeaderVisitor;

        impl<'de> serde::de::Visitor<'de> for HeaderVisitor {
            type Value = TypeHeader;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an object with a 'type' member")
            }

            fn visit_map<A>(self, mut map: A) -> Result<TypeHeader, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut name = None;
                while let Some(key) = map.next_key::<String>()? {
                    if key == "type" {
                        // Last one wins, as it did when the whole document was
                        // decoded into a `Value`.
                        name = Some(map.next_value::<TypeName>()?);
                    } else {
                        // Walked for syntax, not decoded: a body that is valid
                        // JSON but the wrong shape still reports its own
                        // `serde` complaint, and a broken one is still
                        // malformed.
                        map.next_value::<serde::de::IgnoredAny>()?;
                    }
                }
                Ok(TypeHeader::Object(name))
            }

            // The rest are walked the same way, so trailing or malformed
            // content is still `Malformed` rather than "not an object".
            fn visit_seq<A>(self, mut seq: A) -> Result<TypeHeader, A::Error>
            where
                A: serde::de::SeqAccess<'de>,
            {
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(TypeHeader::NotAnObject)
            }

            fn visit_bool<E>(self, _: bool) -> Result<TypeHeader, E> {
                Ok(TypeHeader::NotAnObject)
            }

            fn visit_i64<E>(self, _: i64) -> Result<TypeHeader, E> {
                Ok(TypeHeader::NotAnObject)
            }

            fn visit_u64<E>(self, _: u64) -> Result<TypeHeader, E> {
                Ok(TypeHeader::NotAnObject)
            }

            fn visit_f64<E>(self, _: f64) -> Result<TypeHeader, E> {
                Ok(TypeHeader::NotAnObject)
            }

            fn visit_str<E>(self, _: &str) -> Result<TypeHeader, E> {
                Ok(TypeHeader::NotAnObject)
            }

            fn visit_string<E>(self, _: String) -> Result<TypeHeader, E> {
                Ok(TypeHeader::NotAnObject)
            }

            fn visit_unit<E>(self) -> Result<TypeHeader, E> {
                Ok(TypeHeader::NotAnObject)
            }
        }

        deserializer.deserialize_any(HeaderVisitor)
    }
}

/// The name a refused message reports itself under.
///
/// A body that is not JSON at all is `Malformed` with the parser's own
/// complaint; a well-formed one names a type or is rejected for not having
/// one.
fn type_header(bytes: &[u8]) -> Result<String, ParseError> {
    let header =
        serde_json::from_slice::<TypeHeader>(bytes).map_err(|e| ParseError::Malformed {
            message: e.to_string(),
        })?;
    match header {
        TypeHeader::NotAnObject => Err(ParseError::NotAnObject),
        TypeHeader::Object(None) => Err(ParseError::MissingType),
        TypeHeader::Object(Some(TypeName::String(name))) => Ok(name),
        // `{"type":5}`, `{"type":null}`, `{"type":{}}`, `{"type":true}` — the
        // shapes that used to reach a `strcmp()` on NULL.
        TypeHeader::Object(Some(TypeName::Other)) => Err(ParseError::MissingType),
    }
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
            | "viewport.snapshot.complete"
            | "shell.focus"
            | "shell.overview"
            | "session.save"
            | "session.query"
            | "session.lock"
            | "session.lock.query"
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
            r#"{"type":[]}"#,
            r#"{"type":{"x":[1,2,3]}}"#,
            r#"{}"#,
            // The last `type` wins, as it did when the document was read
            // into a `Value` — a trailing non-string is missing, even
            // though an earlier one named a real type.
            r#"{"type":"view.close","type":5}"#,
            r#"{"type":"view.close","type":{}}"#,
        ] {
            assert_eq!(
                parse(raw.as_bytes()).unwrap_err(),
                ParseError::MissingType,
                "{raw}"
            );
        }
        // A large non-string `type` tree is walked for syntax and discarded
        // without being built, but it is still just missing.
        let wide = format!(r#"{{"type":{{"x":[{}]}}}}"#, vec!["1"; 10_000].join(","));
        assert_eq!(
            parse(wide.as_bytes()).unwrap_err(),
            ParseError::MissingType,
            "wide non-string type"
        );
    }

    #[test]
    fn a_broken_document_is_malformed_whatever_its_type_says() {
        // The name-only scan skips the members it does not read, so a document
        // that is not JSON still has to be caught — by walking it for syntax,
        // and by the request decoder's own complaint when it could not even
        // read the bytes.
        for raw in [
            b"[1,".as_slice(),
            b"[1, 2] x",
            b"\"hi\" x",
            b"{ nope",
            br#"{"type":"view.close","id":1} x"#,
        ] {
            let error = parse(raw).unwrap_err();
            assert!(
                matches!(error, ParseError::Malformed { .. }),
                "{:?} -> {error:?}",
                String::from_utf8_lossy(raw)
            );
        }
    }

    /// Nesting past `serde_json`'s recursion limit is not readable by the
    /// request decoder, so it stays `Malformed` — the name scan walks nested
    /// values opaquely and would otherwise take `type` at its word.
    #[test]
    fn nesting_past_the_recursion_limit_is_malformed() {
        let deep = format!(
            "{{\"type\":\"view.focus\",\"x\":{}{}}}",
            "[".repeat(2000),
            "]".repeat(2000)
        );
        let error = parse(deep.as_bytes()).unwrap_err();
        assert_eq!(error.context(), "ipc");
        assert!(matches!(error, ParseError::Malformed { .. }), "{error:?}");
    }

    /// The name scan keeps the last `type` member, as reading the document into
    /// a `Value` did.
    #[test]
    fn a_repeated_type_is_reported_by_its_last_value() {
        let error = parse(br#"{"type":"view.close","type":"view.teleport"}"#).unwrap_err();
        assert_eq!(error.context(), "view.teleport");
        let error = parse(br#"{"type":5,"type":"view.teleport"}"#).unwrap_err();
        assert_eq!(error.context(), "view.teleport");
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
        assert_eq!(
            declared.len(),
            115,
            "Request variant count drifted: {declared:?}"
        );
        for variant in declared {
            assert!(
                is_known_type(variant.wire_name),
                "{} is not in is_known_type",
                variant.wire_name
            );
        }
    }

    /// Exact wire vocabulary: 115 `Request` + 48 `Event` = 159 distinct
    /// names, with 4 bidirectional overlaps. Pinning the counts (rather
    /// than `>=` floors) makes enum/classifier/docs drift fail here.
    #[test]
    fn wire_vocabulary_counts_and_bidirectional_set_are_exact() {
        use std::collections::HashSet;
        let request: HashSet<&str> = crate::schema::request_variants()
            .iter()
            .map(|v| v.wire_name)
            .collect();
        let event: HashSet<&str> = crate::schema::event_variants()
            .iter()
            .map(|v| v.wire_name)
            .collect();
        assert_eq!(request.len(), 115, "Request count drifted");
        assert_eq!(event.len(), 48, "Event count drifted");
        let overlap: HashSet<&str> = request.intersection(&event).copied().collect();
        assert_eq!(
            overlap,
            HashSet::from([
                "session.lock",
                "session.unlock",
                "shell.command",
                "tray.menu.closed",
            ]),
            "bidirectional set drifted"
        );
        assert_eq!(
            request.union(&event).count(),
            159,
            "distinct wire-name count drifted"
        );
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

    /// The name an unknown type reports itself under is carried in the error
    /// event's `context`, echoed in its message, and written to the debug
    /// log on every refusal — so it is capped before it is stored. The
    /// longest type name either side dispatches is 28 bytes
    /// (`config.focus_crosses_outputs`); 64 bytes keeps every real name
    /// intact, suffix and all, and a name past it is shown as a
    /// char-boundary prefix plus `…`, with the oversized name never
    /// reaching the event or the log.
    #[test]
    fn a_huge_unknown_type_name_is_truncated_before_it_is_echoed() {
        let huge = ["a".repeat(100_000), "é".repeat(100_000)];
        for name in huge {
            let raw = format!(r#"{{"type":"{name}"}}"#);
            let error = parse(raw.as_bytes()).unwrap_err();
            let shown = error.context();
            assert!(
                shown.len() <= MAX_TYPE_NAME_BYTES + "…".len(),
                "context is {} bytes",
                shown.len()
            );
            assert!(shown.ends_with('…'), "{shown:?}");
            assert!(
                error.to_string().len() <= shown.len() + "unknown IPC message type ''".len(),
                "message is {} bytes",
                error.to_string().len()
            );
            let Event::Error { context, message } = error.to_event() else {
                panic!("a refused message must become an error event");
            };
            assert_eq!(context, shown);
            assert!(
                message.len() < 200,
                "event message is {} bytes",
                message.len()
            );
        }
    }

    /// A serde complaint about a known type's body embeds the offending
    /// value: `invalid type: string "aaa…", expected u32 …`. Uncapped, a
    /// string near the framing ceiling was copied whole into the stored
    /// `ParseError`, the `Event::Error` sent back, and the log line — the
    /// same echo the unknown-type name cap already bounds, on the other
    /// field of the same error. The stored message is capped at
    /// construction, so every copy downstream inherits the bound; the
    /// prefix (what was wrong, with what) survives, the tail does not.
    #[test]
    fn a_huge_bad_body_message_is_truncated_before_it_is_echoed() {
        for filler in ["a".repeat(100_000), "é".repeat(100_000)] {
            let raw = format!(r#"{{"type":"view.focus","id":"{filler}"}}"#);
            let error = parse(raw.as_bytes()).unwrap_err();
            let ParseError::BadBody { name, message } = &error else {
                panic!("should be a bad body, not {error:?}");
            };
            assert_eq!(name, "view.focus");
            assert!(
                message.len() <= MAX_ERROR_MESSAGE_BYTES + "…".len(),
                "message is {} bytes",
                message.len()
            );
            assert!(message.ends_with('…'), "{message:?}");
            assert!(message.contains("invalid type"), "{message}");
            let Event::Error {
                message: event_message,
                ..
            } = error.to_event()
            else {
                panic!("a refused message must become an error event");
            };
            assert!(
                event_message.len() < MAX_ERROR_MESSAGE_BYTES + 100,
                "event message is {} bytes",
                event_message.len()
            );
        }
        // A short complaint is untouched, position and all.
        let error = parse(br#"{"type":"view.focus","id":"seven"}"#).unwrap_err();
        let ParseError::BadBody { message, .. } = &error else {
            panic!("should be a bad body, not {error:?}");
        };
        assert!(message.contains("seven"), "{message}");
        assert!(!message.ends_with('…'), "{message}");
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

    /// `parse` has to reach the same value the enum does, and reach it on the
    /// direct path: this is the message the shell sends for every window on
    /// every frame while a layout moves, and the tagged enum buffers it twice
    /// before the body is read.
    #[test]
    fn a_layout_message_parses_the_same_way_on_both_paths() {
        let raw = br#"{"type":"view.layout","id":3,"x":10,"y":20,"width":800,"height":600,"scale":0.5,"clip":{"height":40},"floating":true}"#;
        let expected: Request = serde_json::from_slice(raw).expect("the enum reads it");
        assert_eq!(parse(raw).unwrap(), expected);
        assert!(
            request::decode_view_layout(raw).is_some(),
            "the fast path declined the message it exists for"
        );
    }

    /// The direct path does not get to invent its own way of refusing a body:
    /// a layout the enum would reject is still reported against `view.layout`.
    #[test]
    fn a_malformed_layout_is_still_a_bad_body() {
        let error = parse(br#"{"type":"view.layout","id":"three"}"#).unwrap_err();
        assert_eq!(error.context(), "view.layout");
        assert!(matches!(error, ParseError::BadBody { .. }), "{error:?}");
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
