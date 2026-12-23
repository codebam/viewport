// SPDX-License-Identifier: GPL-3.0-or-later
//
// `viewport mcp` — a persistent stdio MCP server speaking ONE control socket
// connection for the whole session.
//
// The control socket trusts only the compositor's own executable (/proc/<pid>/
// exe attestation; docs/ipc.md § Control-socket trust) or its supervised shell
// children. A Node MCP server therefore has to shell out to `viewport msg` for
// every message: one click is a pointer move and two button messages across
// three processes, and typing a character is two to four more. This subcommand
// is the same executable as the compositor, so it is trusted directly, opens
// exactly one control-socket connection at startup, and keeps it for the whole
// session. `viewport msg` is untouched: scripts still work the way they did.
//
// The tool shape is a fused capture/token one:
//
//   * capture        — one view.query on the persistent connection, returning a
//                      snapshot_id, the focused view, and an opaque per-window
//                      token `sXXXXXXXX:ID` for every mapped window (trusted
//                      rect/pid included). Each window also carries its
//                      AT-SPI-indexed `elements` (real accessibility tree
//                      looked up by the trusted pid through `org.a11y.Bus` on
//                      the session bus) with per-element tokens
//                      `sXXXXXXXX:ID:eN`. `since` sends a diff query against an
//                      earlier snapshot_id; a snapshot that has aged out of
//                      this process's history is refused as `stale_snapshot`.
//                      With no a11y bus or no registered app the window still
//                      gets its window-rect token and an empty `elements` list
//                      plus a structured `code` — capture degrades honestly
//                      instead of failing.
//   * click/scroll/  — element actions by window token (or raw coordinates for
//     type/key/        the shell/desk) mapped to the same seat injection
//     set_value/move   messages `viewport msg` sends (input.pointer/button/
//                      scroll and osk.key). The same actions with an `element`
//                      selector act on the AT-SPI accessible in the
//                      background instead: `click` → `org.a11y.atspi.Action.
//                      DoAction`, `set_value` → Value.CurrentValue or
//                      EditableText.SetTextContents, `type` → EditableText.
//                      InsertText at the caret. The verdict says which rung
//                      served it (`path: "ax" | "pixel" | "foreground"`);
//                      AX actions set `verified: true` and `effect:
//                      "confirmed"` only after an AT-SPI read-back proves the
//                      change, and pixel/foreground seat injection stays
//                      `verified: false` (honest unverifiable input). Every
//                      capture expires the previous snapshot's tokens: a token
//                      from an earlier capture is refused as `stale_token`
//                      rather than acted on silently. Verdicts are honest and
//                      split: a separate `focus` object reports the target,
//                      before/after ids, and verdict (`changed`,
//                      `already_focused`, `focus_lost`, `suspected_noop` or
//                      `unverifiable`), and `effect` is `confirmed` only when
//                      focus actually changed to the target — an already
//                      focused target is `unverifiable`, not a false
//                      confirmation. `suspected_noop` means the after-capture
//                      shows the expected focus change did not happen. A
//                      tokenless pixel click resolves the snapshot window under
//                      (x, y) and focuses it before injecting, so subsequent
//                      `type`/`key` reach the clicked window. Selectors are
//                      validated per action rather than silently ignored, and
//                      a missing element lookup preserves the window's a11y
//                      degradation code when its list is empty for that reason.
//                      Any action can ask for `capture_after` (boolean, or
//                      `"summary"`/`"diff"`/`"full"`), which embeds a capture
//                      in the same tool result; tool JSON is compact unless
//                      `pretty: true` is passed.
//   * wait_for       — waits on the connection's broadcast stream for
//                      view.focused / view.added / view.props (or any other
//                      named event) with a timeout; refuses timeout_ms above
//                      its 60000 ms ceiling instead of clamping, prefers the
//                      newest matching backlog event, and reports from_backlog.
//   * run_steps      — up to 64 actions, pre-validated (shape, selectors,
//                      unsupported actions, and step-level capture_after are
//                      refused before any action executes), stop at the first
//                      runtime failure, with one trailing diff observe in the
//                      same result.
//   * screenshot     — grim fallback (documented below): the transport spawns
//                      grim once for the image and returns PNG bytes as MCP
//                      image content. An in-process wlr-screencopy client would
//                      need wayland-protocols-wlr as a runtime dependency, and
//                      adding a dependency is outside this change's file set;
//                      grim is already the documented screenshot path for the
//                      Node server and the dsh plugin, and it stays a spawn
//                      only for screenshots, not for capture/actions. The call
//                      can select one output (`output`), crop to one captured
//                      window's placed rect (`window`, a token or id from the
//                      latest capture), and downscale the returned image with
//                      `scale` in (0.0, 1.0] (grim's image scale factor,
//                      aspect ratio preserved). No selector preserves the
//                      full-desktop default and opens no control socket.
//
// Locked-session refusals: this bridge drains queued `session.lock` /
// `session.unlock` broadcasts before acting, resets its observed lock state on
// every connect/reconnect, and asks the compositor for the authoritative lock
// state (`session.lock.query` → `session.lock.state`) before injecting. It
// returns the structured error code `session_locked` instead of sending input
// into a locked session, including one that was already locked before this
// process started or reconnected. The compositor's own gate is the second
// layer: `input.*` gets a structured `error`, and `osk.key` while locked is
// accepted only from a supervised shell connection (the built-in lock screen's
// own on-screen keyboard), so MCP `type`/`key`/`set_value` cannot reach the
// lock-screen password field even if a check were racy. An unmap-able keysym
// comes back as an `osk.key` compositor error rather than a silent no-op.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use serde_json::{json, Map, Value};

// `viewport msg`'s control-socket discovery, permission checks and fallback
// peer authentication, compiled from the same source file so the bridge and
// the CLI can never disagree about which socket a session means. Included as a
// child of this module so its `pub(super)` items are visible here; loading the
// same source a second time is deliberate rather than copying it.
#[allow(clippy::duplicate_mod)]
#[path = "msg/socket.rs"]
mod socket;

/// How long to wait for a control-socket answer before giving up.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

/// The same inert round trip `viewport msg` sends behind a no-reply message.
const BARRIER: &str = "{\"type\":\"viewport.msg.barrier\"}";
const BARRIER_CONTEXT: &str = "viewport.msg.barrier";

/// The most one compositor line may occupy before the peer is treated as
/// something other than the compositor (same bound as msg.rs).
const MAX_LINE: usize = 64 << 20;

/// Typing budget, matching the Node transport's limit.
const MAX_TYPE_CHARS: usize = 2000;

/// Batched steps cap, from the task contract.
const MAX_STEPS: usize = 64;

/// `wait_for` timeout ceiling. Values above this are refused rather than
/// silently clamped, so a caller cannot believe it waited longer than it did.
const MAX_WAIT_FOR_TIMEOUT_MS: u64 = 60_000;

/// Bound on the recent-broadcast queue `wait_for` scans.
const MAX_BACKLOG: usize = 256;

/// Bound on snapshot_id -> seq history for `since` diff reads.
const MAX_SNAPSHOT_HISTORY: usize = 64;

/// Longest any one D-Bus call on the session or accessibility bus may take.
/// The a11y bus is an optional side channel: a wedged or absent bus must
/// degrade capture and refuse an AX action with a structured code, never hang
/// the bridge.
const A11Y_TIMEOUT: Duration = Duration::from_secs(2);

/// How long an AX action waits for the toolkit to apply the action before the
/// read-back is declared unverified.
const A11Y_READBACK_TIMEOUT: Duration = Duration::from_millis(1500);
const A11Y_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Bounded walk of one window's AT-SPI tree: enough for real dialog/form trees
/// without letting a pathological tree turn one capture into an unbounded
/// crawl. These are the defaults; `capture` can override them per call with
/// `max_elements`, `depth` and `max_text`. Truncation is reported per window
/// as `elements_truncated: true` alongside `elements_count`.
const MAX_A11Y_ELEMENTS: usize = 256;
const MAX_A11Y_DEPTH: usize = 16;
const MAX_A11Y_TEXT: usize = 4096;

/// Hard ceilings for the per-call capture bounds, so a caller cannot turn a
/// capture into an unbounded tree crawl by asking for a huge bound.
const MAX_A11Y_ELEMENTS_LIMIT: usize = 10_000;
const MAX_A11Y_DEPTH_LIMIT: usize = 64;
const MAX_A11Y_TEXT_LIMIT: usize = 65_536;

const TOOL_NAME: &str = "viewport";
const SERVER_NAME: &str = "viewport";
const SERVER_VERSION: &str = "0.2.0";
const PROTOCOL_VERSION: &str = "2025-06-18";

const USAGE: &str = "\
usage: viewport mcp [--socket PATH]

A persistent stdio MCP server for computer use on a running Viewport session.
It speaks MCP JSON-RPC on stdin/stdout and keeps ONE control-socket connection
open for the lifetime of the process; capture, token actions, wait_for and
run_steps all travel over that one connection. `screenshot` is the documented
grim fallback and spawns grim per image.

Options:
  --socket PATH   name the compositor socket explicitly. Otherwise the same
                  discovery as `viewport msg`: $VIEWPORT_SOCKET, then
                  $XDG_RUNTIME_DIR/viewport-$WAYLAND_DISPLAY.sock, then the
                  newest private viewport-*.sock (peer-authenticated).
  -h, --help      this
";

const INSTRUCTIONS: &str = "\
The `viewport` tool drives the real Viewport desktop this harness runs at, over \
one persistent control-socket connection. Start with `capture`: it returns a \
snapshot_id, the focused window, an opaque token (sXXXXXXXX:ID) for every \
mapped window, and each window's AT-SPI-indexed `elements` with tokens \
(sXXXXXXXX:ID:eN). `screenshot` returns a PNG; pass `output` (an output name, \
e.g. a window's `output` from capture) to capture one screen, `window` (a \
token or id from capture) to capture that window's rect, or `scale` in \
(0.0, 1.0] to downscale the image (aspect ratio preserved); with no selector \
it captures the full desktop. Act on a window's pixels with its `token` (click/scroll/\
type/key/set_value), or act in the background on an accessible element with \
`element` (an element token, or an index plus the window token) for click/\
set_value/type. On a token click, omitting x/y clicks the window centre; supplying both treats them as window-local pixels from the window rect's top-left (the window is focused press-free first). Element actions use AT-SPI (DoAction, Value.CurrentValue, \
EditableText) and work on occluded windows; they report `path: ax` and set \
`verified: true` and `effect: confirmed` only after an accessibility read-back \
proves the change. Seat injection reports `path: foreground` (window token) or \
`path: pixel` (raw coordinates), with `verified: false`; a separate `focus` \
verdict reports whether focus actually changed, so an already-focused target \
leaves `effect: unverifiable` instead of confirming a no-op. A tokenless pixel \
click resolves and focuses the window under (x, y). Per-action selectors are \
validated: conflicting or unsupported selectors (scroll token+x/y, move token, \
element plus button/x/y, key/scroll/move element, string element plus token) \
are refused as invalid_argument. Missing element indices preserve the a11y \
degradation code (a11y_unavailable/a11y_no_app/a11y_no_pid) instead of \
no_such_element. A token from an earlier capture is refused as stale_token, so \
re-capture (or use `capture_after` on the action and take tokens from the \
returned after_capture) before the next token action. Capture returns compact \
JSON by default (pass `pretty: true` for indented output) and accepts bounding \
knobs `elements` (default true), `window`, `max_elements`, `max_text` and \
`depth`; `capture_after` takes true/false or \"summary\" (metadata-only), \
\"diff\" (changed windows) and \"full\". When no accessibility bus or app is \
present, capture still returns window tokens with `elements: []` and a \
structured `code`. Pass `since` to capture for a delta read (unchanged windows \
are omitted and their cached elements reused); `wait_for` waits on \
view.focused/added/props with a timeout (refusing timeout_ms above 60000 \
instead of clamping, and preferring the newest backlog match); `run_steps` \
batches up to 64 actions with one trailing diff observe, validates every step \
before executing any, and rejects step-level `capture_after`. Input lands in \
the real session a person is sitting at; keep them told what you are about to \
do.";

/// A structured tool failure. `code` is the stable string callers switch on.
#[derive(Debug)]
struct ToolError {
    code: &'static str,
    message: String,
}

impl ToolError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    fn json(&self) -> Value {
        json!({ "ok": false, "code": self.code, "message": self.message })
    }
}

fn invalid(message: impl Into<String>) -> ToolError {
    ToolError::new("invalid_argument", message)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Rect {
    x: i64,
    y: i64,
    width: i64,
    height: i64,
}

impl Rect {
    fn center(&self) -> (f64, f64) {
        (
            self.x as f64 + self.width as f64 / 2.0,
            self.y as f64 + self.height as f64 / 2.0,
        )
    }

    fn to_json(self) -> Value {
        json!({ "x": self.x, "y": self.y, "width": self.width, "height": self.height })
    }
}

/// One AT-SPI-accessible node in a window's accessibility tree, addressed in
/// the API by its per-snapshot index and element token. `dest`/`path` are the
/// real D-Bus coordinates kept server-side only: callers act through the token
/// so a new capture invalidates every element together with the window tokens.
#[derive(Debug, Clone)]
struct ElementInfo {
    index: usize,
    role: String,
    name: String,
    description: String,
    interfaces: Vec<String>,
    actions: Vec<String>,
    value: Option<f64>,
    value_text: Option<String>,
    text: Option<String>,
    editable: bool,
    dest: String,
    path: String,
}

impl ElementInfo {
    fn has_interface(&self, interface: &str) -> bool {
        self.interfaces.iter().any(|item| item == interface)
    }

    fn to_json(&self, tag: u32, view_id: u32) -> Value {
        let mut object = Map::new();
        object.insert("index".into(), json!(self.index));
        object.insert(
            "token".into(),
            json!(format!("s{tag:08x}:{view_id}:e{}", self.index)),
        );
        object.insert("role".into(), json!(self.role));
        object.insert("name".into(), json!(self.name));
        if !self.description.is_empty() {
            object.insert("description".into(), json!(self.description));
        }
        object.insert("interfaces".into(), json!(self.interfaces));
        if !self.actions.is_empty() {
            object.insert("actions".into(), json!(self.actions));
        }
        if let Some(value) = self.value {
            object.insert("value".into(), json!(value));
        }
        if let Some(text) = &self.value_text {
            if !text.is_empty() {
                object.insert("value_text".into(), json!(text));
            }
        }
        if let Some(text) = &self.text {
            object.insert("text".into(), json!(text));
        }
        object.insert("editable".into(), json!(self.editable));
        Value::Object(object)
    }
}

#[derive(Debug, Clone)]
struct WindowInfo {
    id: u32,
    title: String,
    app_id: String,
    output: String,
    tag: Option<String>,
    rect: Option<Rect>,
    pid: Option<i64>,
    minimized: bool,
    floating: bool,
    elements: Vec<ElementInfo>,
    /// True when the bounded AT-SPI walk stopped at an element/depth/text
    /// limit, so `elements` is a prefix rather than the whole tree.
    elements_truncated: bool,
    /// Set when the window's element list is empty because the AX rung could
    /// not serve it (`a11y_unavailable`, `a11y_no_app`, ...). The window-rect
    /// token still works on the pixel/foreground rung.
    a11y_code: Option<&'static str>,
}

impl WindowInfo {
    fn from_view_added(event: &Value) -> Option<Self> {
        let id = event
            .get("id")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())?;
        let text = |key: &str| {
            event
                .get(key)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        Some(Self {
            id,
            title: text("title"),
            app_id: text("app_id"),
            output: text("output"),
            tag: event.get("tag").and_then(Value::as_str).map(str::to_owned),
            rect: event.get("rect").and_then(parse_rect),
            pid: event.get("pid").and_then(Value::as_u64).map(|v| v as i64),
            minimized: event
                .get("minimized")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            floating: event
                .get("floating")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            elements: Vec::new(),
            elements_truncated: false,
            a11y_code: None,
        })
    }

    fn common_json(&self, tag: u32, focused: u32) -> Map<String, Value> {
        let mut object = Map::new();
        object.insert("token".into(), json!(format!("s{tag:08x}:{}", self.id)));
        object.insert("id".into(), json!(self.id));
        object.insert("title".into(), json!(self.title));
        object.insert("app_id".into(), json!(self.app_id));
        object.insert("output".into(), json!(self.output));
        if let Some(rect) = self.rect {
            object.insert("rect".into(), rect.to_json());
        }
        if let Some(pid) = self.pid {
            object.insert("pid".into(), json!(pid));
        }
        if let Some(tag) = &self.tag {
            object.insert("tag".into(), json!(tag));
        }
        object.insert("minimized".into(), json!(self.minimized));
        object.insert("floating".into(), json!(self.floating));
        object.insert("focused".into(), json!(focused == self.id));
        object
    }

    fn to_json(&self, tag: u32, focused: u32) -> Value {
        let mut object = self.common_json(tag, focused);
        let elements: Vec<Value> = self
            .elements
            .iter()
            .map(|element| element.to_json(tag, self.id))
            .collect();
        object.insert("elements_count".into(), json!(elements.len()));
        if self.elements_truncated {
            object.insert("elements_truncated".into(), json!(true));
        }
        object.insert("elements".into(), Value::Array(elements));
        if let Some(code) = self.a11y_code {
            object.insert("elements_code".into(), json!(code));
        }
        Value::Object(object)
    }

    /// A compact window card for `capture_after: "summary"`: metadata and the
    /// fresh token, without the AT-SPI element list.
    fn to_summary_json(&self, tag: u32, focused: u32) -> Value {
        Value::Object(self.common_json(tag, focused))
    }

    /// A window card for a capture that asked for `elements: false`: the
    /// element list is omitted from the response even when a cached one is
    /// still held internally for a later delta.
    fn to_omitted_elements_json(&self, tag: u32, focused: u32) -> Value {
        let mut object = self.common_json(tag, focused);
        object.insert("elements".into(), json!([]));
        object.insert("elements_count".into(), json!(0));
        object.insert("elements_omitted".into(), json!(true));
        Value::Object(object)
    }
}

fn json_int(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_f64().filter(|f| f.is_finite()).map(|f| f as i64))
}

fn parse_rect(value: &Value) -> Option<Rect> {
    let object = value.as_object()?;
    let field = |key: &str| json_int(object.get(key)?);
    Some(Rect {
        x: field("x")?,
        y: field("y")?,
        width: field("width")?,
        height: field("height")?,
    })
}

/// An opaque snapshot identifier: `s` plus eight lowercase hex digits. The tag
/// is not the compositor's raw seq; `history` maps it back to the seq the
/// compositor gave us, so callers cannot stumble onto a different trust scope's
/// seq by guessing.
fn parse_snapshot_id(text: &str) -> Option<u32> {
    let hex = text.strip_prefix('s')?;
    if hex.len() != 8
        || !hex
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return None;
    }
    u32::from_str_radix(hex, 16).ok()
}

fn parse_token(token: &str) -> Option<(u32, u32)> {
    let (snapshot, id) = token.split_once(':')?;
    let tag = parse_snapshot_id(snapshot)?;
    if id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some((tag, id.parse::<u32>().ok()?))
}

/// An element token is the window token plus `:e<index>`:
/// `sXXXXXXXX:ID:eN`. The index addresses the element list from the same
/// snapshot as the window token, so both expire together on the next capture.
fn parse_element_token(token: &str) -> Option<(u32, u32, usize)> {
    let (snapshot, rest) = token.split_once(':')?;
    let tag = parse_snapshot_id(snapshot)?;
    let (id, element) = rest.split_once(":e")?;
    if id.is_empty()
        || !id.bytes().all(|byte| byte.is_ascii_digit())
        || element.is_empty()
        || !element.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    Some((tag, id.parse::<u32>().ok()?, element.parse().ok()?))
}

#[derive(Debug, Clone)]
struct Snapshot {
    tag: u32,
    focused: u32,
    windows: BTreeMap<u32, WindowInfo>,
}

impl Snapshot {
    fn id(&self) -> String {
        format!("s{:08x}", self.tag)
    }
}

#[derive(Debug)]
enum Incoming {
    Event(Value),
    Timeout,
    Eof,
}

struct Conn {
    stream: UnixStream,
    reader: BufReader<UnixStream>,
    partial: String,
}

impl Conn {
    fn open(socket_override: Option<&Path>) -> Result<Self, ToolError> {
        let (path, peer_unproven) = match socket_override {
            Some(path) => {
                socket::validate_socket(path).map_err(|detail| {
                    ToolError::new(
                        "compositor_unavailable",
                        format!("could not connect to {}: {detail}", path.display()),
                    )
                })?;
                (path.to_path_buf(), false)
            }
            None => match socket::discover()
                .map_err(|detail| ToolError::new("compositor_unavailable", detail))?
            {
                socket::Discovered::Named(path) => (path, false),
                socket::Discovered::Newest(path) => (path, true),
            },
        };
        let stream = UnixStream::connect(&path).map_err(|error| {
            ToolError::new(
                "compositor_unavailable",
                format!("could not connect to {}: {error}", path.display()),
            )
        })?;
        if peer_unproven {
            socket::authenticate_peer(&stream)
                .map_err(|detail| ToolError::new("socket_refused", detail))?;
        }
        let reader = BufReader::new(stream.try_clone().map_err(|error| {
            ToolError::new(
                "compositor_unavailable",
                format!("could not read from {}: {error}", path.display()),
            )
        })?);
        Ok(Self {
            stream,
            reader,
            partial: String::new(),
        })
    }

    fn write_line(&mut self, text: &str) -> Result<(), ToolError> {
        let mut bytes = Vec::with_capacity(text.len() + 1);
        bytes.extend_from_slice(text.as_bytes());
        bytes.push(b'\n');
        self.stream.write_all(&bytes).map_err(|error| {
            ToolError::new(
                "compositor_disconnected",
                format!("could not write to the control socket: {error}"),
            )
        })
    }

    /// Read one newline-delimited JSON message before `deadline` (or forever
    /// when `None`), keeping any half line a timeout interrupted in `partial`.
    fn next(&mut self, deadline: Option<Instant>) -> Result<Incoming, ToolError> {
        loop {
            match deadline {
                Some(deadline) => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Ok(Incoming::Timeout);
                    }
                    self.stream.set_read_timeout(Some(left)).map_err(|error| {
                        ToolError::new(
                            "compositor_disconnected",
                            format!("could not set a read timeout: {error}"),
                        )
                    })?;
                }
                None => self.stream.set_read_timeout(None).map_err(|error| {
                    ToolError::new(
                        "compositor_disconnected",
                        format!("could not set a read timeout: {error}"),
                    )
                })?,
            }
            let room = MAX_LINE + 1 - self.partial.len();
            match self
                .reader
                .by_ref()
                .take(room as u64)
                .read_line(&mut self.partial)
            {
                Ok(0) => return Ok(Incoming::Eof),
                Ok(_) => {
                    if !self.partial.ends_with('\n') && self.partial.len() > MAX_LINE {
                        return Err(ToolError::new(
                            "protocol_error",
                            format!("the compositor sent a line longer than {MAX_LINE} bytes"),
                        ));
                    }
                    let line = std::mem::take(&mut self.partial);
                    let line = line.trim();
                    if line.is_empty() {
                        continue;
                    }
                    let value: Value = serde_json::from_str(line).map_err(|error| {
                        ToolError::new(
                            "protocol_error",
                            format!("the compositor sent something unreadable: {error}"),
                        )
                    })?;
                    return Ok(Incoming::Event(value));
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error)
                    if error.kind() == ErrorKind::WouldBlock
                        || error.kind() == ErrorKind::TimedOut =>
                {
                    return Ok(Incoming::Timeout)
                }
                Err(error) => {
                    return Err(ToolError::new(
                        "compositor_disconnected",
                        format!("could not read from the control socket: {error}"),
                    ))
                }
            }
        }
    }
}

fn event_type(event: &Value) -> Option<&str> {
    event.get("type").and_then(Value::as_str)
}

/// Per-call capture bounds for the AT-SPI walk (the defaults are the module
/// `MAX_A11Y_*` constants).
#[derive(Debug, Clone, Copy)]
struct A11yBounds {
    enabled: bool,
    max_elements: usize,
    max_depth: usize,
    max_text: usize,
}

impl Default for A11yBounds {
    fn default() -> Self {
        Self {
            enabled: true,
            max_elements: MAX_A11Y_ELEMENTS,
            max_depth: MAX_A11Y_DEPTH,
            max_text: MAX_A11Y_TEXT,
        }
    }
}

#[derive(Debug, Clone)]
enum WindowFilter {
    Id(u32),
    Text(String),
}

impl WindowFilter {
    fn matches(&self, window: &WindowInfo) -> bool {
        match self {
            Self::Id(id) => window.id == *id,
            Self::Text(needle) => {
                let app = window.app_id.to_lowercase();
                let title = window.title.to_lowercase();
                app == *needle || title == *needle || app.contains(needle) || title.contains(needle)
            }
        }
    }
}

#[derive(Debug, Clone, Default)]
struct CaptureOptions {
    bounds: A11yBounds,
    window: Option<WindowFilter>,
    summary: bool,
}

impl CaptureOptions {
    fn summary() -> Self {
        Self {
            bounds: A11yBounds {
                enabled: false,
                ..A11yBounds::default()
            },
            window: None,
            summary: true,
        }
    }
}

/// What `capture_after` asked for: off (absent/false), a lightweight summary,
/// a delta diff (also what boolean `true` still means), or a full snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureAfter {
    Off,
    Summary,
    Diff,
    Full,
}

impl CaptureAfter {
    fn is_on(self) -> bool {
        self != Self::Off
    }
}

struct Bridge {
    socket_override: Option<PathBuf>,
    timeout: Duration,
    conn: Option<Conn>,
    backlog: VecDeque<Value>,
    /// `Some(true)` while a session.lock broadcast observed on this connection
    /// says the session is locked; `None` before any lock event was seen.
    locked: Option<bool>,
    /// Latest focus known from a snapshot terminator or a live view.focused.
    focused_hint: Option<u32>,
    current: Option<Snapshot>,
    history: HashMap<u32, u64>,
    history_order: VecDeque<u32>,
    tag_nonce: u32,
    tag_counter: u32,
}

impl Bridge {
    fn new(socket_override: Option<PathBuf>) -> Self {
        let timeout_ms = std::env::var("VIEWPORT_MCP_TIMEOUT_MS")
            .ok()
            .and_then(|text| text.parse::<u64>().ok())
            .filter(|ms| *ms > 0)
            .unwrap_or(DEFAULT_TIMEOUT.as_millis() as u64);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let tag_nonce = ((nanos ^ (u64::from(std::process::id()) << 32)) as u32) | 1;
        Self {
            socket_override,
            timeout: Duration::from_millis(timeout_ms),
            conn: None,
            backlog: VecDeque::new(),
            locked: None,
            focused_hint: None,
            current: None,
            history: HashMap::new(),
            history_order: VecDeque::new(),
            tag_nonce,
            tag_counter: 0,
        }
    }

    fn ensure_conn(&mut self) -> Result<(), ToolError> {
        if self.conn.is_none() {
            self.conn = Some(Conn::open(self.socket_override.as_deref())?);
            // A fresh connection has not heard any lock edge: never carry the
            // previous connection's observed state across a reconnect.
            self.locked = None;
        }
        Ok(())
    }

    fn fresh_tag(&mut self, seq: u64) -> u32 {
        use std::hash::{Hash, Hasher};
        loop {
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            self.tag_nonce.hash(&mut hasher);
            self.tag_counter.hash(&mut hasher);
            seq.hash(&mut hasher);
            self.tag_counter = self.tag_counter.wrapping_add(1);
            let tag = (hasher.finish() & 0xffff_ffff) as u32;
            if !self.history.contains_key(&tag)
                && self
                    .current
                    .as_ref()
                    .is_none_or(|snapshot| snapshot.tag != tag)
            {
                return tag;
            }
        }
    }

    fn note_event(&mut self, event: &Value) {
        match event_type(event) {
            Some("session.lock") => self.locked = Some(true),
            Some("session.unlock") => self.locked = Some(false),
            Some("view.focused") => {
                if let Some(id) = event.get("id").and_then(Value::as_u64) {
                    self.focused_hint = u32::try_from(id).ok();
                }
            }
            _ => {}
        }
    }

    fn push_backlog(&mut self, event: Value) {
        let keep = matches!(
            event_type(&event),
            Some(
                "view.focused"
                    | "view.added"
                    | "view.props"
                    | "view.removed"
                    | "view.anr"
                    | "session.lock"
                    | "session.unlock"
            )
        );
        if !keep {
            return;
        }
        if self.backlog.len() >= MAX_BACKLOG {
            self.backlog.pop_front();
        }
        self.backlog.push_back(event);
    }

    /// Consume whatever the compositor already queued on this connection,
    /// without blocking, so queued broadcasts (especially session.lock) are
    /// seen before the next tool acts.
    fn drain_broadcasts(&mut self) -> Result<(), ToolError> {
        if self.conn.is_none() {
            return Ok(());
        }
        loop {
            let readable = {
                let conn = self.conn.as_ref().expect("connected");
                if !conn.reader.buffer().is_empty() {
                    true
                } else {
                    let mut fds = libc::pollfd {
                        fd: conn.stream.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    // SAFETY: one valid pollfd, and poll does not retain it.
                    let ready = unsafe { libc::poll(&mut fds, 1, 0) };
                    ready > 0 && (fds.revents & libc::POLLIN) != 0
                }
            };
            if !readable {
                return Ok(());
            }
            let incoming = {
                let conn = self.conn.as_mut().expect("connected");
                conn.next(Some(Instant::now() + Duration::from_millis(100)))
            };
            match incoming {
                Ok(Incoming::Event(event)) => {
                    self.note_event(&event);
                    self.push_backlog(event);
                }
                Ok(Incoming::Timeout) => return Ok(()),
                Ok(Incoming::Eof) => {
                    self.conn = None;
                    return Ok(());
                }
                Err(error) => {
                    self.conn = None;
                    return Err(error);
                }
            }
        }
    }

    fn check_locked(&mut self) -> Result<(), ToolError> {
        self.drain_broadcasts()?;
        // Broadcasts only describe edges this connection saw; a connection
        // made after a lock already started — or after a reconnect — has
        // seen none. Ask the compositor for the authoritative state before
        // letting an action inject anything.
        self.refresh_lock_state()?;
        if self.locked == Some(true) {
            return Err(ToolError::new(
                "session_locked",
                "the session is locked; the compositor refuses input and focus changes while the lock screen is up",
            ));
        }
        Ok(())
    }

    /// Query the compositor's authoritative lock state (`session.lock.query` →
    /// `session.lock.state`) and store it in `locked`.
    ///
    /// The compositor's `session.lock`/`session.unlock` broadcasts are edges,
    /// not state: a bridge that starts or reconnects while the session is
    /// already locked receives neither. This query answers the connection
    /// directly so `check_locked` never trusts a stale `None`/`Some(false)`.
    fn refresh_lock_state(&mut self) -> Result<(), ToolError> {
        self.ensure_conn()?;
        self.write_lines(&[r#"{"type":"session.lock.query"}"#.to_owned()])?;
        let deadline = Instant::now() + self.timeout;
        loop {
            let incoming = {
                let conn = self.conn.as_mut().ok_or_else(|| {
                    ToolError::new("compositor_disconnected", "not connected to the compositor")
                })?;
                conn.next(Some(deadline))
            };
            match incoming {
                Ok(Incoming::Event(event)) => {
                    self.note_event(&event);
                    match event_type(&event) {
                        Some("session.lock.state") => {
                            let locked =
                                event
                                    .get("locked")
                                    .and_then(Value::as_bool)
                                    .ok_or_else(|| {
                                        ToolError::new(
                                            "protocol_error",
                                            "session.lock.state carried no boolean `locked`",
                                        )
                                    })?;
                            self.locked = Some(locked);
                            return Ok(());
                        }
                        Some("error") => {
                            let context = event
                                .get("context")
                                .and_then(Value::as_str)
                                .unwrap_or("ipc");
                            if context == "session.lock.query" || context == "ipc" {
                                let text = event
                                    .get("message")
                                    .and_then(Value::as_str)
                                    .unwrap_or("refused");
                                return Err(ToolError::new(
                                    "refused",
                                    format!("{context}: {text}"),
                                ));
                            }
                            self.push_backlog(event);
                        }
                        _ => self.push_backlog(event),
                    }
                }
                Ok(Incoming::Timeout) => {
                    return Err(ToolError::new(
                        "timeout",
                        "session.lock.query was not answered in time",
                    ))
                }
                Ok(Incoming::Eof) => {
                    self.conn = None;
                    return Err(ToolError::new(
                        "compositor_disconnected",
                        "the compositor closed the control socket",
                    ));
                }
                Err(error) => {
                    self.conn = None;
                    return Err(error);
                }
            }
        }
    }

    fn write_lines(&mut self, lines: &[String]) -> Result<(), ToolError> {
        self.ensure_conn()?;
        let outcome = {
            let conn = self.conn.as_mut().expect("connected");
            let mut outcome: Result<(), ToolError> = Ok(());
            for line in lines {
                if let Err(error) = conn.write_line(line) {
                    outcome = Err(error);
                    break;
                }
            }
            outcome
        };
        if outcome.is_err() {
            self.conn = None;
        }
        outcome
    }

    /// Send no-reply messages and one barrier behind them; return the first
    /// refusal, or Ok once the barrier's own refusal confirms everything in
    /// front of it was handled. The barrier semantics are `viewport msg`'s.
    fn commit(&mut self, messages: &[Value]) -> Result<(), ToolError> {
        let mut lines: Vec<String> = messages.iter().map(Value::to_string).collect();
        lines.push(BARRIER.to_owned());
        self.write_lines(&lines)?;
        let deadline = Instant::now() + self.timeout;
        loop {
            let incoming = {
                let conn = self.conn.as_mut().ok_or_else(|| {
                    ToolError::new("compositor_disconnected", "not connected to the compositor")
                })?;
                conn.next(Some(deadline))
            };
            match incoming {
                Ok(Incoming::Event(event)) => {
                    self.note_event(&event);
                    if event_type(&event) == Some("error") {
                        let context = event
                            .get("context")
                            .and_then(Value::as_str)
                            .unwrap_or("ipc");
                        if context == BARRIER_CONTEXT {
                            if self.locked == Some(true) {
                                return Err(ToolError::new(
                                    "session_locked",
                                    "the session is locked; the compositor refuses input and focus changes while the lock screen is up",
                                ));
                            }
                            return Ok(());
                        }
                        let message = event
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("refused");
                        if message.contains("the session is locked") {
                            return Err(ToolError::new(
                                "session_locked",
                                "the session is locked; the compositor refuses input and focus changes while the lock screen is up",
                            ));
                        }
                        return Err(ToolError::new("refused", format!("{context}: {message}")));
                    }
                    self.push_backlog(event);
                }
                Ok(Incoming::Timeout) => {
                    return Err(ToolError::new(
                        "timeout",
                        "the compositor did not confirm the message in time",
                    ))
                }
                Ok(Incoming::Eof) => {
                    self.conn = None;
                    return Err(ToolError::new(
                        "compositor_disconnected",
                        "the compositor closed the control socket",
                    ));
                }
                Err(error) => {
                    self.conn = None;
                    return Err(error);
                }
            }
        }
    }

    fn resolve_since(&self, since: Option<&Value>) -> Result<(Option<u64>, Value), ToolError> {
        match since {
            None | Some(Value::Null) => Ok((None, Value::Null)),
            Some(Value::Number(number)) => {
                let seq = number.as_u64().ok_or_else(|| {
                    invalid("`since` as a number must be a non-negative snapshot seq")
                })?;
                Ok((Some(seq), Value::Number(number.clone())))
            }
            Some(Value::String(text)) => {
                if let Some(tag) = parse_snapshot_id(text) {
                    let seq = self.history.get(&tag).copied().ok_or_else(|| {
                        ToolError::new(
                            "stale_snapshot",
                            format!(
                                "snapshot `{text}` is unknown or expired; call capture \
                                 without `since` for a full snapshot"
                            ),
                        )
                    })?;
                    Ok((Some(seq), Value::String(text.clone())))
                } else if let Ok(seq) = text.parse::<u64>() {
                    Ok((Some(seq), Value::String(text.clone())))
                } else {
                    Err(invalid(format!(
                        "`since` must be a snapshot_id like s1a2b3c4, not `{text}`"
                    )))
                }
            }
            Some(_) => Err(invalid(
                "`since` must be a snapshot_id string or a snapshot seq number",
            )),
        }
    }

    fn capture_with_since(&mut self, since: Option<&Value>) -> Result<Value, ToolError> {
        self.capture_with_options(since, &CaptureOptions::default())
    }

    fn capture_with_options(
        &mut self,
        since: Option<&Value>,
        options: &CaptureOptions,
    ) -> Result<Value, ToolError> {
        let (since_seq, since_label) = self.resolve_since(since)?;
        let mut message = Map::new();
        message.insert("type".into(), Value::String("view.query".into()));
        if let Some(seq) = since_seq {
            message.insert("since".into(), json!(seq));
        }
        self.write_lines(&[Value::Object(message).to_string()])?;

        let deadline = Instant::now() + self.timeout;
        let mut added: Vec<Value> = Vec::new();
        let mut removed: Vec<u32> = Vec::new();
        let (seq, focused, full);
        loop {
            let incoming = {
                let conn = self.conn.as_mut().ok_or_else(|| {
                    ToolError::new("compositor_disconnected", "not connected to the compositor")
                })?;
                conn.next(Some(deadline))
            };
            match incoming {
                Ok(Incoming::Event(event)) => {
                    self.note_event(&event);
                    match event_type(&event) {
                        Some("error") => {
                            let context = event
                                .get("context")
                                .and_then(Value::as_str)
                                .unwrap_or("ipc");
                            if context == "view.query" || context == "ipc" {
                                let text = event
                                    .get("message")
                                    .and_then(Value::as_str)
                                    .unwrap_or("refused");
                                return Err(ToolError::new(
                                    "refused",
                                    format!("{context}: {text}"),
                                ));
                            }
                            self.push_backlog(event);
                        }
                        Some("view.added") => {
                            added.push(event);
                        }
                        Some("view.removed") => {
                            if let Some(id) = event
                                .get("id")
                                .and_then(Value::as_u64)
                                .and_then(|v| u32::try_from(v).ok())
                            {
                                removed.push(id);
                            }
                        }
                        Some("viewport.snapshot.complete") => {
                            seq = event.get("seq").and_then(Value::as_u64).ok_or_else(|| {
                                ToolError::new(
                                    "protocol_error",
                                    "viewport.snapshot.complete carried no seq",
                                )
                            })?;
                            focused = event
                                .get("focused")
                                .and_then(Value::as_u64)
                                .map(|v| v as u32)
                                .unwrap_or(0);
                            full = event.get("full").and_then(Value::as_bool).unwrap_or(false);
                            break;
                        }
                        _ => self.push_backlog(event),
                    }
                }
                Ok(Incoming::Timeout) => {
                    return Err(ToolError::new(
                        "timeout",
                        "view.query was not answered in time",
                    ))
                }
                Ok(Incoming::Eof) => {
                    self.conn = None;
                    return Err(ToolError::new(
                        "compositor_disconnected",
                        "the compositor closed the control socket",
                    ));
                }
                Err(error) => {
                    self.conn = None;
                    return Err(error);
                }
            }
        }

        let tag = self.fresh_tag(seq);
        // In delta mode the bridge keeps the cached windows untouched except
        // for the ones the compositor announced as added/changed: their cached
        // `elements` (and `a11y_code`/truncation flag) are reused instead of
        // re-walking AT-SPI, and only changed windows are serialized back.
        let (mut windows, changed, walk_ids): (BTreeMap<u32, WindowInfo>, Vec<u32>, BTreeSet<u32>) =
            if full {
                let mut map = BTreeMap::new();
                for event in &added {
                    if let Some(window) = WindowInfo::from_view_added(event) {
                        map.insert(window.id, window);
                    }
                }
                let ids: BTreeSet<u32> = map.keys().copied().collect();
                let changed = ids.iter().copied().collect::<Vec<u32>>();
                (map, changed, ids)
            } else {
                let previous = self.current.as_ref();
                let previous_focused = previous.map(|snapshot| snapshot.focused);
                let mut map = previous
                    .map(|snapshot| snapshot.windows.clone())
                    .unwrap_or_default();
                for id in &removed {
                    map.remove(id);
                }
                let mut added_ids: BTreeSet<u32> = BTreeSet::new();
                for event in &added {
                    if let Some(window) = WindowInfo::from_view_added(event) {
                        added_ids.insert(window.id);
                        map.insert(window.id, window);
                    }
                }
                let mut changed: BTreeSet<u32> = added_ids.clone();
                // `focused` is part of a window's serialized card, so a window
                // whose focus flag flipped is changed too; its elements are
                // reused from cache rather than re-walked.
                if let Some(previous_focused) = previous_focused {
                    for id in map.keys().copied().collect::<Vec<u32>>() {
                        if !changed.contains(&id) && (previous_focused == id) != (focused == id) {
                            changed.insert(id);
                        }
                    }
                }
                let changed = changed.into_iter().collect::<Vec<u32>>();
                (map, changed, added_ids)
            };

        // Walk AT-SPI only for windows whose compositor metadata changed (all
        // windows for a full snapshot), and only when the caller left elements
        // enabled and the window filter matched. Focus-only changes and
        // unchanged windows keep their cached elements.
        let targets: BTreeSet<u32> = if options.summary || !options.bounds.enabled {
            BTreeSet::new()
        } else {
            walk_ids
                .into_iter()
                .filter(|id| {
                    windows.get(id).is_some_and(|window| {
                        options
                            .window
                            .as_ref()
                            .is_none_or(|filter| filter.matches(window))
                    })
                })
                .collect()
        };
        let (a11y_summary, top_code) =
            attach_a11y_elements(&mut windows, &targets, &options.bounds);

        let emitted_ids: Vec<u32> = (if full {
            windows.keys().copied().collect::<Vec<u32>>()
        } else {
            changed
        })
        .into_iter()
        .filter(|id| {
            windows.get(id).is_some_and(|window| {
                options
                    .window
                    .as_ref()
                    .is_none_or(|filter| filter.matches(window))
            })
        })
        .collect();

        let snapshot_id = format!("s{tag:08x}");
        let windows_json: Vec<Value> = emitted_ids
            .iter()
            .filter_map(|id| windows.get(id))
            .map(|window| {
                if options.summary {
                    window.to_summary_json(tag, focused)
                } else if options.bounds.enabled {
                    window.to_json(tag, focused)
                } else {
                    window.to_omitted_elements_json(tag, focused)
                }
            })
            .collect();
        let changed_out: Vec<u32> = emitted_ids;
        self.history.insert(tag, seq);
        self.history_order.push_back(tag);
        while self.history_order.len() > MAX_SNAPSHOT_HISTORY {
            if let Some(old) = self.history_order.pop_front() {
                self.history.remove(&old);
            }
        }
        self.focused_hint = Some(focused);
        self.current = Some(Snapshot {
            tag,
            focused,
            windows,
        });

        let mut result = json!({
            "ok": true,
            "action": "capture",
            "snapshot_id": snapshot_id,
            "seq": seq,
            "full": full,
            "delta": !full,
            "since": since_label,
            "focused": focused,
            "windows": windows_json,
            "changed": changed_out,
            "removed": removed,
            "a11y": a11y_summary,
        });
        if options.summary {
            if let Some(object) = result.as_object_mut() {
                object.insert("summary".into(), json!(true));
            }
        }
        if let Some(code) = top_code {
            if let Some(object) = result.as_object_mut() {
                object.insert("code".into(), json!(code));
            }
        }
        Ok(result)
    }

    /// `capture` action: parse the per-call bounding knobs and run the query.
    fn capture_action(&mut self, args: &Map<String, Value>) -> Result<Value, ToolError> {
        let options = parse_capture_options(args)?;
        self.capture_with_options(args.get("since"), &options)
    }

    fn resolve_token(&self, token: &str) -> Result<(u32, WindowInfo), ToolError> {
        let (tag, view_id) = parse_token(token).ok_or_else(|| {
            invalid(format!(
                "token `{token}` must look like sXXXXXXXX:ID (eight lowercase hex \
                 digits, a colon, and the window id) from the latest capture"
            ))
        })?;
        let snapshot = self.current.as_ref().ok_or_else(|| {
            ToolError::new(
                "stale_token",
                "no capture has been taken yet; call capture first",
            )
        })?;
        if tag != snapshot.tag {
            return Err(ToolError::new(
                "stale_token",
                format!(
                    "token `{token}` has expired: it belongs to an earlier snapshot; \
                     the current snapshot is {} — act with a token from it or capture again",
                    snapshot.id()
                ),
            ));
        }
        let window = snapshot.windows.get(&view_id).ok_or_else(|| {
            ToolError::new(
                "no_such_view",
                format!(
                    "window {view_id} is not in snapshot {}; capture again",
                    snapshot.id()
                ),
            )
        })?;
        Ok((view_id, window.clone()))
    }

    fn token_rect(&self, token: &str) -> Result<(u32, Rect), ToolError> {
        let (view_id, window) = self.resolve_token(token)?;
        let rect = window.rect.ok_or_else(|| {
            ToolError::new(
                "no_rect",
                format!(
                    "window {view_id} has no placed rect in the snapshot; the shell has \
                     not laid it out yet — wait and capture again"
                ),
            )
        })?;
        Ok((view_id, rect))
    }

    fn token_center(&self, token: &str) -> Result<(u32, f64, f64), ToolError> {
        let (view_id, rect) = self.token_rect(token)?;
        let (x, y) = rect.center();
        Ok((view_id, x, y))
    }

    /// Translate window-local pixel coordinates inside `token`'s placed rect
    /// into layout coordinates. Out-of-bounds or non-finite offsets are refused
    /// rather than silently falling back to the window centre.
    fn token_local_point(&self, token: &str, x: f64, y: f64) -> Result<(u32, f64, f64), ToolError> {
        let (view_id, rect) = self.token_rect(token)?;
        if !x.is_finite() || !y.is_finite() {
            return Err(invalid(format!(
                "window-local click coordinates ({x}, {y}) for window {view_id} must be finite numbers"
            )));
        }
        if x < 0.0 || y < 0.0 || x >= rect.width as f64 || y >= rect.height as f64 {
            return Err(invalid(format!(
                "window-local click ({x}, {y}) is outside window {view_id}'s {}x{} rect; \
                 x must be in 0..{} and y in 0..{} (omit x and y to click the centre)",
                rect.width, rect.height, rect.width, rect.height
            )));
        }
        Ok((view_id, rect.x as f64 + x, rect.y as f64 + y))
    }

    /// Resolve the window under layout `(x, y)` from the current snapshot.
    ///
    /// A synthetic `input.button` enters at the pointer grab rather than the
    /// compositor's click-to-focus gate, so a tokenless pixel click uses this
    /// to focus the window it lands on explicitly (`view.focus`) before the
    /// seat injection. Snapshot cards carry no explicit z-order; prefer the
    /// stacking band (floating above tiled), then the focused window, then the
    /// highest id, and skip minimized windows.
    fn view_at(&self, x: f64, y: f64) -> Option<u32> {
        let snapshot = self.current.as_ref()?;
        let mut best: Option<(bool, bool, u32)> = None;
        for window in snapshot.windows.values() {
            if window.minimized {
                continue;
            }
            let Some(rect) = window.rect else {
                continue;
            };
            if rect.width <= 0 || rect.height <= 0 {
                continue;
            }
            let left = rect.x as f64;
            let top = rect.y as f64;
            let right = left + rect.width as f64;
            let bottom = top + rect.height as f64;
            if x < left || y < top || x >= right || y >= bottom {
                continue;
            }
            let rank = (window.floating, snapshot.focused == window.id, window.id);
            if best.is_none_or(|current| rank > current) {
                best = Some(rank);
            }
        }
        best.map(|(_, _, id)| id)
    }

    /// Resolve an `element` argument (an element token string, or an integer
    /// index with a window token) against the current snapshot. An element from
    /// an older snapshot is refused as `stale_token`, same as a window token.
    fn resolve_element(
        &self,
        args: &Map<String, Value>,
    ) -> Result<Option<ResolvedElement>, ToolError> {
        let selected = match args.get("element") {
            None | Some(Value::Null) => return Ok(None),
            Some(value) => value,
        };
        match selected {
            Value::String(token) => {
                if opt_string(args, "token")?.is_some() {
                    return Err(invalid(
                        "`element` as an element token already names its window; omit `token` \
                         (or pass `element` as an integer index with `token`)",
                    ));
                }
                let (tag, view_id, index) = parse_element_token(token).ok_or_else(|| {
                    invalid(format!(
                        "`element` token `{token}` must look like sXXXXXXXX:ID:eN from the latest capture"
                    ))
                })?;
                let snapshot = self.current.as_ref().ok_or_else(|| {
                    ToolError::new(
                        "stale_token",
                        "no capture has been taken yet; call capture first",
                    )
                })?;
                if tag != snapshot.tag {
                    return Err(ToolError::new(
                        "stale_token",
                        format!(
                            "element token `{token}` has expired: it belongs to an earlier snapshot; \
                             the current snapshot is {} — capture again",
                            snapshot.id()
                        ),
                    ));
                }
                let window = snapshot.windows.get(&view_id).ok_or_else(|| {
                    ToolError::new(
                        "no_such_view",
                        format!(
                            "window {view_id} is not in snapshot {}; capture again",
                            snapshot.id()
                        ),
                    )
                })?;
                let element = window
                    .elements
                    .get(index)
                    .cloned()
                    .ok_or_else(|| element_missing_error(view_id, index, window))?;
                Ok(Some(ResolvedElement {
                    view_id,
                    window: window.clone(),
                    element,
                    token: token.clone(),
                }))
            }
            Value::Number(number) => {
                let index = number
                    .as_u64()
                    .and_then(|value| usize::try_from(value).ok())
                    .ok_or_else(|| invalid("`element` index must be a non-negative integer"))?;
                let token_arg = opt_string(args, "token")?;
                let snapshot = self.current.as_ref().ok_or_else(|| {
                    ToolError::new(
                        "stale_token",
                        "no capture has been taken yet; call capture first",
                    )
                })?;
                let (view_id, window) = match token_arg {
                    Some(token) => self.resolve_token(&token)?,
                    None => {
                        if snapshot.windows.len() == 1 {
                            let (id, window) = snapshot.windows.iter().next().expect("one window");
                            (*id, window.clone())
                        } else {
                            return Err(invalid(
                                "`element` as an index needs `token` (the window token) unless \
                                 the snapshot has exactly one window",
                            ));
                        }
                    }
                };
                let element = window
                    .elements
                    .get(index)
                    .cloned()
                    .ok_or_else(|| element_missing_error(view_id, index, &window))?;
                let token = format!("s{:08x}:{view_id}:e{index}", snapshot.tag);
                Ok(Some(ResolvedElement {
                    view_id,
                    window,
                    element,
                    token,
                }))
            }
            _ => Err(invalid(
                "`element` must be an element token string or an integer index",
            )),
        }
    }

    /// Run the capture an action's `capture_after` mode asked for: `summary`
    /// (lightweight, no elements), `diff` (delta since the action's baseline;
    /// what boolean `true` still means), or `full`.
    fn run_after_capture(
        &mut self,
        mode: CaptureAfter,
        base_id: Option<&str>,
    ) -> Option<Result<Value, ToolError>> {
        match mode {
            CaptureAfter::Off => None,
            CaptureAfter::Summary => {
                let since = base_id.map(|id| Value::String(id.to_owned()));
                Some(self.capture_with_options(since.as_ref(), &CaptureOptions::summary()))
            }
            CaptureAfter::Diff => {
                let since = base_id.map(|id| Value::String(id.to_owned()));
                Some(self.capture_with_options(since.as_ref(), &CaptureOptions::default()))
            }
            CaptureAfter::Full => Some(self.capture_with_options(None, &CaptureOptions::default())),
        }
    }

    /// Embed an after-capture diff for an AX action whose `effect` is already
    /// derived from its accessibility read-back (not from focus metadata).
    fn embed_after_capture(
        &mut self,
        result: &mut Map<String, Value>,
        base_id: Option<String>,
        capture_after: CaptureAfter,
    ) {
        let Some(outcome) = self.run_after_capture(capture_after, base_id.as_deref()) else {
            return;
        };
        match outcome {
            Ok(value) => {
                result.insert("after_capture".into(), value);
            }
            Err(error) => {
                result.insert("after_capture".into(), error.json());
            }
        }
    }

    fn ax_result(
        &self,
        action: &str,
        view_id: u32,
        resolved: &ResolvedElement,
    ) -> Map<String, Value> {
        let mut result = Map::new();
        result.insert("ok".into(), json!(true));
        result.insert("action".into(), json!(action));
        result.insert("path".into(), json!("ax"));
        result.insert("delivery".into(), json!({"mode": "background"}));
        result.insert("element".into(), json!(resolved.element.index));
        result.insert("element_token".into(), json!(resolved.token));
        result.insert("role".into(), json!(resolved.element.role));
        result.insert("name".into(), json!(resolved.element.name));
        let window_token = self
            .current
            .as_ref()
            .map(|snapshot| format!("s{:08x}:{view_id}", snapshot.tag))
            .unwrap_or_default();
        result.insert("token".into(), json!(window_token));
        result.insert("target_id".into(), json!(view_id));
        result
    }

    fn action_click_element(
        &mut self,
        resolved: ResolvedElement,
        capture_after: CaptureAfter,
        base_id: Option<String>,
    ) -> Result<Value, ToolError> {
        let view_id = resolved.view_id;
        let pid = resolved.window.pid.ok_or_else(|| {
            ToolError::new(
                "a11y_no_pid",
                "the window has no trusted pid in the snapshot; capture again",
            )
        })?;
        let a11y = A11y::connect()?;
        let actions: Vec<(String, String, String)> = dbus_call(
            &a11y.conn,
            &resolved.element.dest,
            &resolved.element.path,
            IFACE_ACTION,
            "GetActions",
            &(),
        )
        .map_err(|error| {
            ToolError::new(
                "a11y_unavailable",
                format!(
                    "could not read AT-SPI actions from element {}: {}",
                    resolved.element.index,
                    zbus_complaint(error)
                ),
            )
        })?;
        let names: Vec<String> = actions.iter().map(|(name, _, _)| name.clone()).collect();
        let Some(action_index) = choose_activation_action(&names) else {
            return Err(ToolError::new(
                "a11y_no_action",
                format!(
                    "element {} ({} {:?}) exposes no activation action (available: {names:?}); \
                     use the window `token` for the pixel/foreground rung",
                    resolved.element.index, resolved.element.role, resolved.element.name
                ),
            ));
        };
        let (before, _) = a11y.elements_for_window(pid, &resolved.window.title)?;
        let before_sig = ax_signature(&before);
        let fired: bool = dbus_call(
            &a11y.conn,
            &resolved.element.dest,
            &resolved.element.path,
            IFACE_ACTION,
            "DoAction",
            &(action_index as i32,),
        )
        .map_err(|error| {
            ToolError::new(
                "a11y_action_refused",
                format!(
                    "AT-SPI DoAction({action_index}) on element {} failed: {}",
                    resolved.element.index,
                    zbus_complaint(error)
                ),
            )
        })?;
        if !fired {
            return Err(ToolError::new(
                "a11y_action_refused",
                format!(
                    "AT-SPI DoAction({action_index}) on element {} returned false",
                    resolved.element.index
                ),
            ));
        }
        let deadline = Instant::now() + A11Y_READBACK_TIMEOUT;
        let mut changed = false;
        loop {
            if let Ok((after, _)) = a11y.elements_for_window(pid, &resolved.window.title) {
                if ax_signature(&after) != before_sig {
                    changed = true;
                    break;
                }
            }
            if Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(A11Y_POLL_INTERVAL);
        }
        let verified = changed;
        let mut result = self.ax_result("click", view_id, &resolved);
        result.insert("element_action".into(), json!(actions[action_index].0));
        result.insert("verified".into(), json!(verified));
        result.insert(
            "effect".into(),
            json!(if verified {
                "confirmed"
            } else {
                "unverifiable"
            }),
        );
        result.insert(
            "readback".into(),
            json!({"kind": "ax_tree_signature", "changed": changed}),
        );
        self.embed_after_capture(&mut result, base_id, capture_after);
        Ok(Value::Object(result))
    }

    fn action_set_value_element(
        &mut self,
        args: &Map<String, Value>,
        resolved: ResolvedElement,
        capture_after: CaptureAfter,
        base_id: Option<String>,
    ) -> Result<Value, ToolError> {
        let value_arg = args
            .get("value")
            .ok_or_else(|| invalid("`value` is required for set_value"))?;
        let (value_text, value_number) = set_value_parts(value_arg)?;
        let view_id = resolved.view_id;
        let a11y = A11y::connect()?;
        let has_value = resolved.element.has_interface(IFACE_VALUE);
        let has_editable = resolved.element.has_interface(IFACE_EDITABLE_TEXT);
        let value_like = matches!(
            resolved.element.role.as_str(),
            "slider" | "spin button" | "scroll bar" | "progress bar" | "dial" | "range"
        ) || !has_editable;
        let mut result = self.ax_result("set_value", view_id, &resolved);
        if has_value && value_like {
            let Some(number) = value_number else {
                return Err(invalid(format!(
                    "element {} ({}) takes a numeric value; got `{value_text}`",
                    resolved.element.index, resolved.element.role
                )));
            };
            set_property(
                &a11y.conn,
                &resolved.element.dest,
                &resolved.element.path,
                IFACE_VALUE,
                "CurrentValue",
                number,
            )
            .map_err(|error| {
                ToolError::new(
                    "a11y_action_refused",
                    format!(
                        "AT-SPI Value.CurrentValue set on element {} failed: {}",
                        resolved.element.index,
                        zbus_complaint(error)
                    ),
                )
            })?;
            let deadline = Instant::now() + A11Y_READBACK_TIMEOUT;
            let mut readback: Option<f64> = None;
            loop {
                if let Ok(property) = get_property(
                    &a11y.conn,
                    &resolved.element.dest,
                    &resolved.element.path,
                    IFACE_VALUE,
                    "CurrentValue",
                ) {
                    if let Ok(value) = f64::try_from(property) {
                        readback = Some(value);
                        if (value - number).abs() < 1e-6 {
                            break;
                        }
                    }
                }
                if Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(A11Y_POLL_INTERVAL);
            }
            let verified = readback.is_some_and(|value| (value - number).abs() < 1e-6);
            result.insert("verified".into(), json!(verified));
            result.insert(
                "effect".into(),
                json!(if verified {
                    "confirmed"
                } else {
                    "unverifiable"
                }),
            );
            result.insert(
                "readback".into(),
                json!({"kind": "value_readback", "value": readback}),
            );
        } else if has_editable {
            let fired: bool = dbus_call(
                &a11y.conn,
                &resolved.element.dest,
                &resolved.element.path,
                IFACE_EDITABLE_TEXT,
                "SetTextContents",
                &value_text.as_str(),
            )
            .map_err(|error| {
                ToolError::new(
                    "a11y_action_refused",
                    format!(
                        "AT-SPI EditableText.SetTextContents on element {} failed: {}",
                        resolved.element.index,
                        zbus_complaint(error)
                    ),
                )
            })?;
            if !fired {
                return Err(ToolError::new(
                    "a11y_action_refused",
                    format!(
                        "AT-SPI EditableText.SetTextContents on element {} returned false",
                        resolved.element.index
                    ),
                ));
            }
            let deadline = Instant::now() + A11Y_READBACK_TIMEOUT;
            let mut readback: Option<String> = None;
            loop {
                if let Ok(text) =
                    a11y_element_text(&a11y.conn, &resolved.element.dest, &resolved.element.path)
                {
                    if text == value_text {
                        readback = Some(text);
                        break;
                    }
                    readback = Some(text);
                }
                if Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(A11Y_POLL_INTERVAL);
            }
            let verified = readback.as_deref() == Some(value_text.as_str());
            result.insert("verified".into(), json!(verified));
            result.insert(
                "effect".into(),
                json!(if verified {
                    "confirmed"
                } else {
                    "unverifiable"
                }),
            );
            result.insert(
                "readback".into(),
                json!({"kind": "text_readback", "value": readback}),
            );
        } else {
            return Err(ToolError::new(
                "a11y_not_settable",
                format!(
                    "element {} ({}) implements neither org.a11y.atspi.Value nor \
                     org.a11y.atspi.EditableText; use `token` for the foreground seat fallback",
                    resolved.element.index, resolved.element.role
                ),
            ));
        }
        result.insert("chars".into(), json!(value_text.chars().count()));
        self.embed_after_capture(&mut result, base_id, capture_after);
        Ok(Value::Object(result))
    }

    fn action_type_element(
        &mut self,
        args: &Map<String, Value>,
        resolved: ResolvedElement,
        capture_after: CaptureAfter,
        base_id: Option<String>,
    ) -> Result<Value, ToolError> {
        let text =
            opt_string(args, "text")?.ok_or_else(|| invalid("`text` is required for type"))?;
        let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        if normalized.chars().count() > MAX_TYPE_CHARS {
            return Err(invalid(format!(
                "`text` is longer than {MAX_TYPE_CHARS} characters"
            )));
        }
        let view_id = resolved.view_id;
        if !resolved.element.has_interface(IFACE_EDITABLE_TEXT) {
            return Err(ToolError::new(
                "a11y_not_editable",
                format!(
                    "element {} ({}) does not implement org.a11y.atspi.EditableText; \
                     pass a window `token` for the foreground typing rung",
                    resolved.element.index, resolved.element.role
                ),
            ));
        }
        let a11y = A11y::connect()?;
        let before = a11y_element_text(&a11y.conn, &resolved.element.dest, &resolved.element.path)
            .map_err(|error| {
                ToolError::new(
                    "a11y_action_refused",
                    format!(
                        "could not read editable text of element {}: {}",
                        resolved.element.index,
                        zbus_complaint(error)
                    ),
                )
            })?;
        let caret = get_property(
            &a11y.conn,
            &resolved.element.dest,
            &resolved.element.path,
            IFACE_TEXT,
            "CaretOffset",
        )
        .ok()
        .and_then(|property| i32::try_from(property).ok())
        .unwrap_or(0)
        .max(0) as usize;
        let before_chars: Vec<char> = before.chars().collect();
        let position = caret.min(before_chars.len());
        let mut expected: String = before_chars[..position].iter().collect();
        expected.push_str(&normalized);
        expected.extend(before_chars[position..].iter());
        let length = normalized.chars().count() as i32;
        let fired: bool = dbus_call(
            &a11y.conn,
            &resolved.element.dest,
            &resolved.element.path,
            IFACE_EDITABLE_TEXT,
            "InsertText",
            &(position as i32, normalized.as_str(), length),
        )
        .map_err(|error| {
            ToolError::new(
                "a11y_action_refused",
                format!(
                    "AT-SPI EditableText.InsertText on element {} failed: {}",
                    resolved.element.index,
                    zbus_complaint(error)
                ),
            )
        })?;
        if !fired {
            return Err(ToolError::new(
                "a11y_action_refused",
                format!(
                    "AT-SPI EditableText.InsertText on element {} returned false",
                    resolved.element.index
                ),
            ));
        }
        let deadline = Instant::now() + A11Y_READBACK_TIMEOUT;
        let mut readback: Option<String> = None;
        loop {
            if let Ok(text) =
                a11y_element_text(&a11y.conn, &resolved.element.dest, &resolved.element.path)
            {
                if text == expected {
                    readback = Some(text);
                    break;
                }
                readback = Some(text);
            }
            if Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(A11Y_POLL_INTERVAL);
        }
        let verified = readback.as_deref() == Some(expected.as_str());
        let mut result = self.ax_result("type", view_id, &resolved);
        result.insert("chars".into(), json!(normalized.chars().count()));
        result.insert("verified".into(), json!(verified));
        result.insert(
            "effect".into(),
            json!(if verified {
                "confirmed"
            } else {
                "unverifiable"
            }),
        );
        result.insert(
            "readback".into(),
            json!({"kind": "text_readback", "value": readback}),
        );
        self.embed_after_capture(&mut result, base_id, capture_after);
        Ok(Value::Object(result))
    }

    /// Embed an after-capture diff (when `capture_after` was asked for) and the
    /// honest `effect` verdict derived from it.
    fn finish_with_verdict(
        &mut self,
        result: &mut Map<String, Value>,
        target: Option<u32>,
        focused_before: Option<u32>,
        base_id: Option<String>,
        capture_after: CaptureAfter,
    ) {
        let mut after: Option<Value> = None;
        if capture_after.is_on() {
            if let Some(outcome) = self.run_after_capture(capture_after, base_id.as_deref()) {
                match outcome {
                    Ok(value) => {
                        after = Some(value.clone());
                        result.insert("after_capture".into(), value);
                    }
                    Err(error) => {
                        result.insert("after_capture".into(), error.json());
                    }
                }
            }
        }
        let (focus, effect) = verdict_from_focus(target, focused_before, after.as_ref());
        if let Some(focus) = focus {
            result.insert("focus".into(), focus);
        }
        result.insert("effect".into(), json!(effect));
    }

    /// Run one input action (`click`, `scroll`, `type`, `key`, `set_value`,
    /// `move`) or `wait_for`. `capture_after_allowed` is false for steps inside
    /// `run_steps`, which get one trailing diff observe instead.
    fn perform_action(
        &mut self,
        action: &str,
        args: &Map<String, Value>,
        capture_after_allowed: bool,
    ) -> Result<Value, ToolError> {
        if action == "wait_for" {
            return self.wait_for(args);
        }
        validate_action_arguments(action, args)?;
        let capture_after = if capture_after_allowed {
            parse_capture_after(args)?
        } else {
            CaptureAfter::Off
        };
        let base_id = self.current.as_ref().map(Snapshot::id);
        let focused_before = self.focused_hint;
        match action {
            "click" => self.action_click(args, capture_after, base_id, focused_before),
            "scroll" => self.action_scroll(args, capture_after, base_id),
            "type" => self.action_type(args, capture_after, base_id, focused_before),
            "key" => self.action_key(args, capture_after, base_id, focused_before),
            "set_value" => self.action_set_value(args, capture_after, base_id, focused_before),
            "move" => self.action_move(args, capture_after, base_id),
            other => Err(ToolError::new(
                "unsupported_action",
                format!("unknown action `{other}`"),
            )),
        }
    }

    fn action_click(
        &mut self,
        args: &Map<String, Value>,
        capture_after: CaptureAfter,
        base_id: Option<String>,
        focused_before: Option<u32>,
    ) -> Result<Value, ToolError> {
        self.check_locked()?;
        if let Some(resolved) = self.resolve_element(args)? {
            return self.action_click_element(resolved, capture_after, base_id);
        }
        let token = opt_string(args, "token")?;
        let (target, x, y) = match &token {
            Some(token) => {
                // With a window token, `x`/`y` are window-local pixels from the
                // rect's top-left. Omitting both keeps the historical
                // token-only behaviour: click the placed centre.
                match (opt_f64(args, "x")?, opt_f64(args, "y")?) {
                    (Some(local_x), Some(local_y)) => {
                        let (view_id, x, y) = self.token_local_point(token, local_x, local_y)?;
                        (Some(view_id), x, y)
                    }
                    (None, None) => {
                        let (view_id, x, y) = self.token_center(token)?;
                        (Some(view_id), x, y)
                    }
                    _ => return Err(invalid(
                        "click with a token needs both x and y (window-local pixels), or neither",
                    )),
                }
            }
            None => {
                let x = req_f64(args, "x")?;
                let y = req_f64(args, "y")?;
                // Synthetic `input.button` bypasses the compositor's
                // click-to-focus gate, so resolve the snapshot window under
                // the pixel and focus it before injecting the press; later
                // `type`/`key` calls then reach the window the click hit.
                let target = self.view_at(x, y);
                (target, x, y)
            }
        };
        if !x.is_finite() || !y.is_finite() {
            return Err(invalid("x and y must be finite layout coordinates"));
        }
        let button = button_code(args)?;
        // The synthetic `input.button` path enters at the pointer grab, not
        // through the backend's `on_pointer_button_at` click-to-focus gate, so
        // a click focuses its target explicitly (`view.focus`) before the seat
        // injection: the token's window for a token click, or the snapshot
        // window under (x, y) for a tokenless pixel click. Without that the
        // click would press a button in the window without ever giving it the
        // keyboard, and the after-capture could only report suspected_noop.
        let mut messages = Vec::new();
        if let Some(id) = target {
            messages.push(json!({"type": "view.focus", "id": id}));
        }
        messages.push(json!({"type": "input.pointer", "x": x, "y": y}));
        messages.push(json!({"type": "input.button", "button": button, "pressed": true}));
        messages.push(json!({"type": "input.button", "button": button, "pressed": false}));
        self.commit(&messages)?;
        let mut result = Map::new();
        result.insert("ok".into(), json!(true));
        result.insert("action".into(), json!("click"));
        result.insert(
            "path".into(),
            json!(if token.is_some() {
                "foreground"
            } else {
                "pixel"
            }),
        );
        result.insert("verified".into(), json!(false));
        result.insert("x".into(), json!(x));
        result.insert("y".into(), json!(y));
        result.insert("button".into(), json!(button));
        if let Some(token) = &token {
            result.insert("token".into(), json!(token));
        }
        if let Some(id) = target {
            result.insert("target_id".into(), json!(id));
        }
        self.finish_with_verdict(&mut result, target, focused_before, base_id, capture_after);
        Ok(Value::Object(result))
    }

    fn action_scroll(
        &mut self,
        args: &Map<String, Value>,
        capture_after: CaptureAfter,
        base_id: Option<String>,
    ) -> Result<Value, ToolError> {
        self.check_locked()?;
        let token = opt_string(args, "token")?;
        let mut target = None;
        let mut point = None;
        if let Some(token) = &token {
            let (view_id, x, y) = self.token_center(token)?;
            target = Some(view_id);
            point = Some((x, y));
        } else {
            match (opt_f64(args, "x")?, opt_f64(args, "y")?) {
                (Some(x), Some(y)) => point = Some((x, y)),
                (None, None) => {}
                _ => return Err(invalid("scroll needs both x and y, or neither")),
            }
        }
        let dx = opt_i32(args, "dx")?.unwrap_or(0);
        let dy = opt_i32(args, "dy")?.unwrap_or(0);
        if dx == 0 && dy == 0 {
            return Err(invalid("scroll needs dx or dy (wheel notches)"));
        }
        let mut messages = Vec::new();
        if let Some((x, y)) = point {
            messages.push(json!({"type": "input.pointer", "x": x, "y": y}));
        }
        messages.push(json!({"type": "input.scroll", "dx": dx, "dy": dy}));
        self.commit(&messages)?;
        let mut result = Map::new();
        result.insert("ok".into(), json!(true));
        result.insert("action".into(), json!("scroll"));
        result.insert("path".into(), json!("pixel"));
        result.insert("verified".into(), json!(false));
        result.insert("dx".into(), json!(dx));
        result.insert("dy".into(), json!(dy));
        if let Some((x, y)) = point {
            result.insert("x".into(), json!(x));
            result.insert("y".into(), json!(y));
        }
        if let Some(token) = &token {
            result.insert("token".into(), json!(token));
        }
        if let Some(id) = target {
            result.insert("target_id".into(), json!(id));
        }
        // A wheel turn does not change focus, so window-metadata captures
        // cannot confirm or refute it; the next capture is for the caller to
        // read, not for a focus verdict.
        self.finish_with_verdict(&mut result, None, None, base_id, capture_after);
        Ok(Value::Object(result))
    }

    fn action_type(
        &mut self,
        args: &Map<String, Value>,
        capture_after: CaptureAfter,
        base_id: Option<String>,
        focused_before: Option<u32>,
    ) -> Result<Value, ToolError> {
        self.check_locked()?;
        if let Some(resolved) = self.resolve_element(args)? {
            return self.action_type_element(args, resolved, capture_after, base_id);
        }
        let text =
            opt_string(args, "text")?.ok_or_else(|| invalid("`text` is required for type"))?;
        let token = opt_string(args, "token")?;
        let mut messages = Vec::new();
        let mut target = None;
        if let Some(token) = &token {
            let (view_id, _) = self.resolve_token(token)?;
            target = Some(view_id);
            messages.push(json!({"type": "view.focus", "id": view_id}));
        }
        messages.extend(type_messages(&text)?);
        self.commit(&messages)?;
        let mut result = Map::new();
        result.insert("ok".into(), json!(true));
        result.insert("action".into(), json!("type"));
        result.insert(
            "path".into(),
            json!(if token.is_some() {
                "foreground"
            } else {
                "pixel"
            }),
        );
        result.insert("verified".into(), json!(false));
        result.insert("chars".into(), json!(text.chars().count()));
        if let Some(token) = &token {
            result.insert("token".into(), json!(token));
        }
        if let Some(id) = target {
            result.insert("target_id".into(), json!(id));
        }
        self.finish_with_verdict(&mut result, target, focused_before, base_id, capture_after);
        Ok(Value::Object(result))
    }

    fn action_key(
        &mut self,
        args: &Map<String, Value>,
        capture_after: CaptureAfter,
        base_id: Option<String>,
        focused_before: Option<u32>,
    ) -> Result<Value, ToolError> {
        self.check_locked()?;
        let chord = opt_string(args, "key")?
            .ok_or_else(|| invalid("`key` is required for key (e.g. Return, ctrl+shift+t)"))?;
        let token = opt_string(args, "token")?;
        let (canonical, keys) = chord_messages(&chord)?;
        let mut messages = Vec::new();
        let mut target = None;
        if let Some(token) = &token {
            let (view_id, _) = self.resolve_token(token)?;
            target = Some(view_id);
            messages.push(json!({"type": "view.focus", "id": view_id}));
        }
        messages.extend(keys);
        self.commit(&messages)?;
        let mut result = Map::new();
        result.insert("ok".into(), json!(true));
        result.insert("action".into(), json!("key"));
        result.insert(
            "path".into(),
            json!(if token.is_some() {
                "foreground"
            } else {
                "pixel"
            }),
        );
        result.insert("verified".into(), json!(false));
        result.insert("key".into(), json!(canonical));
        if let Some(token) = &token {
            result.insert("token".into(), json!(token));
        }
        if let Some(id) = target {
            result.insert("target_id".into(), json!(id));
        }
        self.finish_with_verdict(&mut result, target, focused_before, base_id, capture_after);
        Ok(Value::Object(result))
    }

    /// `set_value` with `element`: AT-SPI write through Value.CurrentValue
    /// (sliders/selects/spin buttons) or EditableText.SetTextContents (inputs),
    /// verified by reading the property/text back. Without `element`: the
    /// foreground seat fallback — focuses the token's window, selects all
    /// (ctrl+a), and types the value through `osk.key`, with `path: "foreground"`
    /// and `verified: false` because seat injection cannot prove the value.
    fn action_set_value(
        &mut self,
        args: &Map<String, Value>,
        capture_after: CaptureAfter,
        base_id: Option<String>,
        focused_before: Option<u32>,
    ) -> Result<Value, ToolError> {
        self.check_locked()?;
        if let Some(resolved) = self.resolve_element(args)? {
            return self.action_set_value_element(args, resolved, capture_after, base_id);
        }
        let token = opt_string(args, "token")?
            .ok_or_else(|| invalid("`token` or `element` is required for set_value"))?;
        let value_arg = args
            .get("value")
            .ok_or_else(|| invalid("`value` is required for set_value"))?;
        let (value, _) = set_value_parts(value_arg)?;
        let (view_id, _) = self.resolve_token(&token)?;
        let mut messages = vec![json!({"type": "view.focus", "id": view_id})];
        messages.push(osk(CTRL_KEYSYM, true));
        tap(b'a' as u32, &mut messages);
        messages.push(osk(CTRL_KEYSYM, false));
        messages.extend(type_messages(&value)?);
        self.commit(&messages)?;
        let mut result = Map::new();
        result.insert("ok".into(), json!(true));
        result.insert("action".into(), json!("set_value"));
        result.insert("path".into(), json!("foreground"));
        result.insert("verified".into(), json!(false));
        result.insert("token".into(), json!(token));
        result.insert("target_id".into(), json!(view_id));
        result.insert("chars".into(), json!(value.chars().count()));
        result.insert(
            "stub".into(),
            json!(
                "no AT-SPI element given: foreground fallback focuses the window, \
                 selects all with ctrl+a, and types `value` as seat-injected keys; \
                 pass `element` for the background AT-SPI set_value path"
            ),
        );
        self.finish_with_verdict(
            &mut result,
            Some(view_id),
            focused_before,
            base_id,
            capture_after,
        );
        Ok(Value::Object(result))
    }

    fn action_move(
        &mut self,
        args: &Map<String, Value>,
        capture_after: CaptureAfter,
        base_id: Option<String>,
    ) -> Result<Value, ToolError> {
        self.check_locked()?;
        let x = req_f64(args, "x")?;
        let y = req_f64(args, "y")?;
        if !x.is_finite() || !y.is_finite() {
            return Err(invalid("x and y must be finite layout coordinates"));
        }
        self.commit(&[json!({"type": "input.pointer", "x": x, "y": y})])?;
        let mut result = Map::new();
        result.insert("ok".into(), json!(true));
        result.insert("action".into(), json!("move"));
        result.insert("path".into(), json!("pixel"));
        result.insert("verified".into(), json!(false));
        result.insert("x".into(), json!(x));
        result.insert("y".into(), json!(y));
        self.finish_with_verdict(&mut result, None, None, base_id, capture_after);
        Ok(Value::Object(result))
    }

    fn wait_for(&mut self, args: &Map<String, Value>) -> Result<Value, ToolError> {
        validate_action_arguments("wait_for", args)?;
        let WaitForSpec {
            events,
            id: id_filter,
            timeout_ms,
        } = parse_wait_for_args(args)?;
        let started = Instant::now();
        let matches = |event: &Value| -> bool {
            let type_matches =
                event_type(event).is_some_and(|kind| events.iter().any(|e| e == kind));
            let id_matches = match id_filter {
                Some(wanted) => event.get("id").and_then(Value::as_u64) == Some(u64::from(wanted)),
                None => true,
            };
            type_matches && id_matches
        };
        // Prefer the newest matching backlog event: a burst of focus changes
        // queued while a capture waited should not hand back an older one and
        // leave the newest buried for the next call.
        if let Some(index) = self.backlog.iter().rposition(&matches) {
            if let Some(event) = self.backlog.remove(index) {
                return Ok(json!({
                    "ok": true,
                    "action": "wait_for",
                    "matched": true,
                    "from_backlog": true,
                    "event": event,
                    "waited_ms": started.elapsed().as_millis() as u64,
                }));
            }
        }
        self.ensure_conn()?;
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            let incoming = {
                let conn = self.conn.as_mut().expect("connected");
                conn.next(Some(deadline))
            };
            match incoming {
                Ok(Incoming::Event(event)) => {
                    self.note_event(&event);
                    if matches(&event) {
                        return Ok(json!({
                            "ok": true,
                            "action": "wait_for",
                            "matched": true,
                            "from_backlog": false,
                            "event": event,
                            "waited_ms": started.elapsed().as_millis() as u64,
                        }));
                    }
                    self.push_backlog(event);
                }
                Ok(Incoming::Timeout) => {
                    return Ok(json!({
                        "ok": true,
                        "action": "wait_for",
                        "matched": false,
                        "from_backlog": false,
                        "timeout": true,
                        "events": events,
                        "waited_ms": started.elapsed().as_millis() as u64,
                    }))
                }
                Ok(Incoming::Eof) => {
                    self.conn = None;
                    return Err(ToolError::new(
                        "compositor_disconnected",
                        "the compositor closed the control socket",
                    ));
                }
                Err(error) => {
                    self.conn = None;
                    return Err(error);
                }
            }
        }
    }

    fn run_steps(&mut self, args: &Map<String, Value>) -> Result<Value, ToolError> {
        let steps = args
            .get("steps")
            .and_then(Value::as_array)
            .ok_or_else(|| invalid("`steps` must be an array of step objects"))?;
        if steps.is_empty() {
            return Err(invalid("`steps` must contain at least one step"));
        }
        if steps.len() > MAX_STEPS {
            return Err(invalid(format!(
                "run_steps accepts at most {MAX_STEPS} steps; got {}",
                steps.len()
            )));
        }
        // Validate every step's shape before any action runs: a later malformed
        // or conflicting step must not leave earlier steps half-executed with
        // side effects already injected. Token existence/staleness stays a
        // runtime step failure so the result can still report which step broke.
        let mut prepared: Vec<(usize, &str, &Map<String, Value>)> = Vec::with_capacity(steps.len());
        for (index, step) in steps.iter().enumerate() {
            let object = step
                .as_object()
                .ok_or_else(|| invalid(format!("step {index} must be an object")))?;
            let action = object
                .get("action")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid(format!("step {index} needs a string `action`")))?;
            if !matches!(
                action,
                "click" | "scroll" | "type" | "key" | "set_value" | "move" | "wait_for"
            ) {
                return Err(ToolError::new(
                    "unsupported_action",
                    format!(
                        "step {index}: `{action}` cannot run inside run_steps \
                         (use click, scroll, type, key, set_value, move or wait_for)"
                    ),
                ));
            }
            match parse_capture_after(object) {
                Ok(CaptureAfter::Off) => {}
                Ok(_) => {
                    return Err(invalid(format!(
                        "step {index}: `capture_after` is not supported inside run_steps; \
                         run_steps appends one trailing diff observe (run the action directly \
                         for its own capture_after)"
                    )));
                }
                Err(error) => {
                    return Err(ToolError::new(
                        error.code,
                        format!("step {index}: {}", error.message),
                    ));
                }
            }
            validate_action_arguments(action, object).map_err(|error| {
                ToolError::new(error.code, format!("step {index}: {}", error.message))
            })?;
            prepared.push((index, action, object));
        }
        self.check_locked()?;
        let before_capture = if self.current.is_none() {
            Some(self.capture_with_since(None)?)
        } else {
            None
        };
        let base_id = self.current.as_ref().map(Snapshot::id);

        let mut results: Vec<Value> = Vec::new();
        let mut success_count = 0usize;
        let mut failed: Option<(usize, &'static str, String)> = None;
        for (index, action, object) in prepared {
            match self.perform_action(action, object, false) {
                Ok(value) => {
                    let ok = value.get("ok").and_then(Value::as_bool) != Some(false);
                    results.push(json!({
                        "index": index,
                        "action": action,
                        "ok": ok,
                        "result": value,
                    }));
                    if ok {
                        success_count += 1;
                    } else {
                        failed = Some((
                            index,
                            "step_failed",
                            format!("step {index} ({action}) failed"),
                        ));
                        break;
                    }
                }
                Err(error) => {
                    results.push(json!({
                        "index": index,
                        "action": action,
                        "ok": false,
                        "code": error.code,
                        "message": error.message,
                    }));
                    failed = Some((index, error.code, error.message));
                    break;
                }
            }
        }

        let observe = match &base_id {
            Some(id) => {
                let since = Value::String(id.clone());
                self.capture_with_since(Some(&since))
            }
            None => self.capture_with_since(None),
        };
        let (observe_json, observe_failure) = match observe {
            Ok(value) => (value, None),
            Err(error) => {
                let json = error.json();
                (json, Some((error.code, error.message)))
            }
        };

        let mut result = Map::new();
        result.insert("action".into(), json!("run_steps"));
        result.insert("steps".into(), Value::Array(results));
        result.insert("completed".into(), json!(success_count));
        result.insert("observe".into(), observe_json);
        if let Some(before) = before_capture {
            result.insert("before_capture".into(), before);
        }
        match failed {
            Some((index, code, message)) => {
                result.insert("ok".into(), json!(false));
                result.insert("failed_step".into(), json!(index));
                result.insert("code".into(), json!(code));
                result.insert("message".into(), json!(message));
            }
            None => match observe_failure {
                Some((code, message)) => {
                    result.insert("ok".into(), json!(false));
                    result.insert("code".into(), json!(code));
                    result.insert("message".into(), json!(message));
                }
                None => {
                    result.insert("ok".into(), json!(true));
                }
            },
        }
        Ok(Value::Object(result))
    }
}

// ---------------------------------------------------------------------------
// AT-SPI accessibility bus (element tokens and background AX actions)
//
// The bridge speaks the org.a11y.atspi D-Bus interfaces directly through
// zbus, which is already in this crate for the portals and Bluetooth workers.
// That is the dependency decision: no `atspi` crate (which would add a second
// zbus major and a glib error stack to the compositor binary) for a protocol
// surface that is five interfaces and one registry lookup. The pid correlation
// is the one cua-driver uses: the registry's root children are application bus
// names, and `org.freedesktop.DBus.GetConnectionUnixProcessID` on the
// accessibility bus maps each name to the process that owns it.

const A11Y_BUS: &str = "org.a11y.Bus";
const A11Y_BUS_PATH: &str = "/org/a11y/bus";
const A11Y_REGISTRY: &str = "org.a11y.atspi.Registry";
const A11Y_ROOT: &str = "/org/a11y/atspi/accessible/root";
const IFACE_ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const IFACE_ACTION: &str = "org.a11y.atspi.Action";
const IFACE_TEXT: &str = "org.a11y.atspi.Text";
const IFACE_EDITABLE_TEXT: &str = "org.a11y.atspi.EditableText";
const IFACE_VALUE: &str = "org.a11y.atspi.Value";
const IFACE_PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const IFACE_DBUS: &str = "org.freedesktop.DBus";

fn dbus_call<B, R>(
    conn: &zbus::Connection,
    dest: &str,
    path: &str,
    interface: &str,
    method: &str,
    body: &B,
) -> zbus::Result<R>
where
    B: serde::Serialize + zbus::DynamicType,
    R: zbus::Type + serde::de::DeserializeOwned,
{
    let reply = zbus::block_on(conn.call_method(Some(dest), path, Some(interface), method, body))?;
    reply.body().deserialize::<R>()
}

fn zbus_complaint(error: zbus::Error) -> String {
    match error {
        zbus::Error::MethodError(name, detail, _) => match detail {
            Some(detail) if !detail.is_empty() => format!("{name}: {detail}"),
            _ => name.to_string(),
        },
        other => other.to_string(),
    }
}

fn prop_string(props: &HashMap<String, zbus::OwnedVariant>, key: &str) -> String {
    props
        .get(key)
        .and_then(|value| <&str>::try_from(value).ok())
        .unwrap_or_default()
        .to_owned()
}

fn prop_f64(props: &HashMap<String, zbus::OwnedVariant>, key: &str) -> Option<f64> {
    props
        .get(key)
        .and_then(|value| f64::try_from(value.clone()).ok())
}

fn prop_i32(props: &HashMap<String, zbus::OwnedVariant>, key: &str) -> Option<i32> {
    props
        .get(key)
        .and_then(|value| i32::try_from(value.clone()).ok())
}

fn get_all_properties(
    conn: &zbus::Connection,
    dest: &str,
    path: &str,
    interface: &str,
) -> zbus::Result<HashMap<String, zbus::OwnedVariant>> {
    dbus_call(conn, dest, path, IFACE_PROPERTIES, "GetAll", &interface)
}

fn get_property(
    conn: &zbus::Connection,
    dest: &str,
    path: &str,
    interface: &str,
    name: &str,
) -> zbus::Result<zbus::OwnedVariant> {
    dbus_call(
        conn,
        dest,
        path,
        IFACE_PROPERTIES,
        "Get",
        &(interface, name),
    )
}

fn set_property(
    conn: &zbus::Connection,
    dest: &str,
    path: &str,
    interface: &str,
    name: &str,
    value: impl Into<zbus::Variant<'static>> + zbus::DynamicType,
) -> zbus::Result<()> {
    let variant = zbus::Variant::new(value);
    dbus_call::<_, ()>(
        conn,
        dest,
        path,
        IFACE_PROPERTIES,
        "Set",
        &(interface, name, variant),
    )
}

struct A11y {
    conn: zbus::Connection,
}

struct A11yApp {
    dest: String,
    root: String,
}

impl A11y {
    fn connect() -> Result<Self, ToolError> {
        let session = zbus::block_on(
            zbus::connection::Builder::session()
                .method_timeout(A11Y_TIMEOUT)
                .build(),
        )
        .map_err(|error| {
            ToolError::new(
                "a11y_unavailable",
                format!(
                    "no session bus for the accessibility bridge: {}",
                    zbus_complaint(error)
                ),
            )
        })?;
        let reply = zbus::block_on(session.call_method(
            Some(A11Y_BUS),
            A11Y_BUS_PATH,
            Some(A11Y_BUS),
            "GetAddress",
            &(),
        ))
        .map_err(|error| {
            ToolError::new(
                "a11y_unavailable",
                format!(
                    "org.a11y.Bus is not reachable on the session bus ({}) — \
                     start at-spi-bus-launcher; capture still returns window tokens \
                     for the pixel/foreground rung",
                    zbus_complaint(error)
                ),
            )
        })?;
        let address: String = reply.body().deserialize().map_err(|error| {
            ToolError::new(
                "a11y_unavailable",
                format!("org.a11y.Bus.GetAddress returned no address: {error}"),
            )
        })?;
        let conn = zbus::block_on(
            zbus::connection::Builder::address(address.as_str())
                .method_timeout(A11Y_TIMEOUT)
                .build(),
        )
        .map_err(|error| {
            ToolError::new(
                "a11y_unavailable",
                format!(
                    "could not connect to the accessibility bus: {}",
                    zbus_complaint(error)
                ),
            )
        })?;
        Ok(Self { conn })
    }

    fn registry_children(&self) -> Result<Vec<(String, String)>, ToolError> {
        let children: Vec<(String, zbus::OwnedObjectPath)> = dbus_call(
            &self.conn,
            A11Y_REGISTRY,
            A11Y_ROOT,
            IFACE_ACCESSIBLE,
            "GetChildren",
            &(),
        )
        .map_err(|error| {
            ToolError::new(
                "a11y_unavailable",
                format!(
                    "the AT-SPI registry did not answer GetChildren: {}",
                    zbus_complaint(error)
                ),
            )
        })?;
        Ok(children
            .into_iter()
            .map(|(dest, path)| (dest, path.to_string()))
            .collect())
    }

    /// The accessibility application whose D-Bus connection is owned by `pid`.
    ///
    /// The accessibility bus is a private bus per session, so the unique name
    /// the registry lists as an application root is that application's own
    /// connection; asking the bus daemon for its Unix pid is the same trusted
    /// correlation cua-driver uses.
    fn app_for_pid(&self, pid: i64) -> Result<A11yApp, ToolError> {
        let children = self.registry_children()?;
        for (dest, root) in children {
            let owner: Result<u32, _> = dbus_call(
                &self.conn,
                IFACE_DBUS,
                "/org/freedesktop/DBus",
                IFACE_DBUS,
                "GetConnectionUnixProcessID",
                &dest.as_str(),
            );
            match owner {
                Ok(owner) if i64::from(owner) == pid => return Ok(A11yApp { dest, root }),
                _ => {}
            }
        }
        Err(ToolError::new(
            "a11y_no_app",
            format!(
                "no accessibility application is registered for pid {pid} — toolkit \
                 accessibility may be off, or the app is XWayland without an AT-SPI \
                 bridge; window-rect tokens still work on the pixel/foreground rung"
            ),
        ))
    }

    fn accessible_name(&self, dest: &str, path: &str) -> zbus::Result<String> {
        let props = get_all_properties(&self.conn, dest, path, IFACE_ACCESSIBLE)?;
        Ok(prop_string(&props, "Name"))
    }

    /// Pick the toplevel accessible for a window: the application root's direct
    /// child whose Name matches the compositor title, the only child when
    /// unambiguous, or the whole application tree as the honest fallback.
    fn window_subtree(&self, app: &A11yApp, title: &str) -> Result<(String, String), ToolError> {
        let children: Vec<(String, zbus::OwnedObjectPath)> = dbus_call(
            &self.conn,
            &app.dest,
            &app.root,
            IFACE_ACCESSIBLE,
            "GetChildren",
            &(),
        )
        .map_err(|error| {
            ToolError::new(
                "a11y_unavailable",
                format!(
                    "could not read the accessibility application tree: {}",
                    zbus_complaint(error)
                ),
            )
        })?;
        let children: Vec<(String, String)> = children
            .into_iter()
            .map(|(dest, path)| (dest, path.to_string()))
            .collect();
        for (dest, path) in &children {
            let dest = if dest.is_empty() { &app.dest } else { dest };
            if let Ok(name) = self.accessible_name(dest, path) {
                if !title.is_empty()
                    && (name == title || (!name.is_empty() && title.contains(&name)))
                {
                    return Ok((dest.clone(), path.clone()));
                }
            }
        }
        if children.len() == 1 {
            let (dest, path) = &children[0];
            let dest = if dest.is_empty() {
                app.dest.clone()
            } else {
                dest.clone()
            };
            return Ok((dest, path.clone()));
        }
        Ok((app.dest.clone(), app.root.clone()))
    }

    fn elements_for_window(
        &self,
        pid: i64,
        title: &str,
    ) -> Result<(Vec<ElementInfo>, bool), ToolError> {
        self.elements_for_window_bounded(pid, title, &A11yBounds::default())
    }

    /// Walk one window's accessible tree under `bounds`. Returns the elements
    /// in walk order plus whether the walk stopped at an element, depth or
    /// text bound.
    fn elements_for_window_bounded(
        &self,
        pid: i64,
        title: &str,
        bounds: &A11yBounds,
    ) -> Result<(Vec<ElementInfo>, bool), ToolError> {
        let app = self.app_for_pid(pid)?;
        let (dest, root) = self.window_subtree(&app, title)?;
        let mut out = Vec::new();
        let mut visited = BTreeSet::new();
        let mut truncated = false;
        self.walk_recursive(
            &dest,
            &root,
            0,
            bounds,
            &mut visited,
            &mut out,
            &mut truncated,
        )
        .map_err(|error| {
            ToolError::new(
                "a11y_unavailable",
                format!("AT-SPI tree walk failed: {}", zbus_complaint(error)),
            )
        })?;
        Ok((out, truncated))
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_recursive(
        &self,
        dest: &str,
        path: &str,
        depth: usize,
        bounds: &A11yBounds,
        visited: &mut BTreeSet<(String, String)>,
        out: &mut Vec<ElementInfo>,
        truncated: &mut bool,
    ) -> zbus::Result<()> {
        if out.len() >= bounds.max_elements {
            *truncated = true;
            return Ok(());
        }
        if depth > bounds.max_depth {
            *truncated = true;
            return Ok(());
        }
        if !visited.insert((dest.to_owned(), path.to_owned())) {
            return Ok(());
        }
        let role = match dbus_call::<_, String>(
            &self.conn,
            dest,
            path,
            IFACE_ACCESSIBLE,
            "GetRoleName",
            &(),
        ) {
            Ok(role) => role,
            Err(_) => return Ok(()),
        };
        let interfaces = dbus_call::<_, Vec<String>>(
            &self.conn,
            dest,
            path,
            IFACE_ACCESSIBLE,
            "GetInterfaces",
            &(),
        )
        .unwrap_or_default();
        let props =
            get_all_properties(&self.conn, dest, path, IFACE_ACCESSIBLE).unwrap_or_default();
        let name = prop_string(&props, "Name");
        let description = prop_string(&props, "Description");
        let mut actions = Vec::new();
        if interfaces.iter().any(|item| item == IFACE_ACTION) {
            if let Ok(list) = dbus_call::<_, Vec<(String, String, String)>>(
                &self.conn,
                dest,
                path,
                IFACE_ACTION,
                "GetActions",
                &(),
            ) {
                actions = list.into_iter().map(|(name, _, _)| name).collect();
            }
        }
        let mut value = None;
        let mut value_text = None;
        if interfaces.iter().any(|item| item == IFACE_VALUE) {
            if let Ok(value_props) = get_all_properties(&self.conn, dest, path, IFACE_VALUE) {
                value = prop_f64(&value_props, "CurrentValue");
                let text = prop_string(&value_props, "Text");
                if !text.is_empty() {
                    value_text = Some(text);
                }
            }
        }
        let editable = interfaces.iter().any(|item| item == IFACE_EDITABLE_TEXT);
        let mut text = None;
        // Text content is read for editable widgets and text roles (where the
        // name is not the value); plain labels already carry their text in
        // Name, so this avoids one call per row of a large list.
        if editable || (interfaces.iter().any(|item| item == IFACE_TEXT) && is_text_role(&role)) {
            let text_props =
                get_all_properties(&self.conn, dest, path, IFACE_TEXT).unwrap_or_default();
            let count = prop_i32(&text_props, "CharacterCount").unwrap_or(0);
            if count > 0 {
                let end = count.min(bounds.max_text as i32);
                if (end as usize) < count as usize {
                    *truncated = true;
                }
                text = dbus_call::<_, String>(
                    &self.conn,
                    dest,
                    path,
                    IFACE_TEXT,
                    "GetText",
                    &(0i32, end),
                )
                .ok();
            } else if editable {
                text = Some(String::new());
            }
        }
        out.push(ElementInfo {
            index: out.len(),
            role,
            name,
            description,
            interfaces,
            actions,
            value,
            value_text,
            text,
            editable,
            dest: dest.to_owned(),
            path: path.to_owned(),
        });
        if let Ok(children) = dbus_call::<_, Vec<(String, zbus::OwnedObjectPath)>>(
            &self.conn,
            dest,
            path,
            IFACE_ACCESSIBLE,
            "GetChildren",
            &(),
        ) {
            for (child_dest, child_path) in children {
                if out.len() >= bounds.max_elements {
                    *truncated = true;
                    break;
                }
                let child_dest = if child_dest.is_empty() {
                    dest.to_owned()
                } else {
                    child_dest
                };
                self.walk_recursive(
                    &child_dest,
                    child_path.as_str(),
                    depth + 1,
                    bounds,
                    visited,
                    out,
                    truncated,
                )?;
            }
        }
        Ok(())
    }
}

/// Fill the targeted windows' `elements` from the real AT-SPI tree for their
/// trusted pid, reusing cached elements for every other window, and report the
/// degradation honestly when the a11y bus or app is absent. Returns
/// `(summary, top_level_code)`: the summary is always the `a11y` object on
/// capture; the code is set on capture when the AX rung could not serve any
/// window (so a caller that only checks `code` sees the degraded path).
fn attach_a11y_elements(
    windows: &mut BTreeMap<u32, WindowInfo>,
    targets: &BTreeSet<u32>,
    bounds: &A11yBounds,
) -> (Value, Option<&'static str>) {
    let mut summary = Map::new();
    if !bounds.enabled {
        let served = windows.values().filter(|w| !w.elements.is_empty()).count();
        summary.insert("enabled".into(), json!(false));
        summary.insert("windows_served".into(), json!(served));
        return (Value::Object(summary), None);
    }
    if targets.is_empty() {
        let served = windows.values().filter(|w| !w.elements.is_empty()).count();
        summary.insert("available".into(), json!(true));
        summary.insert("windows_served".into(), json!(served));
        let top = if served == 0 && !windows.is_empty() {
            windows.values().find_map(|window| window.a11y_code)
        } else {
            None
        };
        return (Value::Object(summary), top);
    }
    match A11y::connect() {
        Ok(a11y) => {
            summary.insert("available".into(), json!(true));
            for id in targets {
                let Some(window) = windows.get_mut(id) else {
                    continue;
                };
                window.elements.clear();
                window.elements_truncated = false;
                window.a11y_code = None;
                let Some(pid) = window.pid else {
                    window.a11y_code = Some("a11y_no_pid");
                    continue;
                };
                match a11y.elements_for_window_bounded(pid, &window.title, bounds) {
                    Ok((elements, truncated)) => {
                        if elements.is_empty() && !truncated {
                            window.a11y_code = Some("a11y_empty");
                        } else {
                            window.elements = elements;
                            window.elements_truncated = truncated;
                        }
                    }
                    Err(error) => {
                        window.a11y_code = Some(error.code);
                    }
                }
            }
            let served = windows.values().filter(|w| !w.elements.is_empty()).count();
            summary.insert("windows_served".into(), json!(served));
            let top = if served == 0 && !windows.is_empty() {
                windows.values().find_map(|window| window.a11y_code)
            } else {
                None
            };
            (Value::Object(summary), top)
        }
        Err(error) => {
            let code = error.code;
            let message = error.message;
            summary.insert("available".into(), json!(false));
            summary.insert("code".into(), json!(code));
            summary.insert("message".into(), json!(message));
            for id in targets {
                if let Some(window) = windows.get_mut(id) {
                    window.elements.clear();
                    window.elements_truncated = false;
                    window.a11y_code = Some(code);
                }
            }
            let served = windows.values().filter(|w| !w.elements.is_empty()).count();
            summary.insert("windows_served".into(), json!(served));
            let top = if served == 0 && !windows.is_empty() {
                Some(code)
            } else {
                None
            };
            (Value::Object(summary), top)
        }
    }
}

fn is_text_role(role: &str) -> bool {
    matches!(
        role,
        "text" | "text box" | "entry" | "password text" | "terminal" | "document web" | "paragraph"
    ) || role.contains("text")
}

/// The element's current text through the Text interface, for read-back after
/// AX text writes. An empty document is Some("").
fn a11y_element_text(conn: &zbus::Connection, dest: &str, path: &str) -> zbus::Result<String> {
    let props = get_all_properties(conn, dest, path, IFACE_TEXT)?;
    let count = prop_i32(&props, "CharacterCount").unwrap_or(0).max(0);
    if count == 0 {
        return Ok(String::new());
    }
    let end = count.min(MAX_A11Y_TEXT as i32);
    dbus_call(conn, dest, path, IFACE_TEXT, "GetText", &(0i32, end))
}

/// A readable fingerprint of a window's accessible tree, used to verify a
/// background `click` changed something. It deliberately ignores D-Bus paths
/// (an implementation may rotate them) and includes the text/value/action state
/// a caller would read back in a fresh capture.
fn ax_signature(elements: &[ElementInfo]) -> Vec<String> {
    elements
        .iter()
        .map(|element| {
            format!(
                "{}|{}|{}|{}|{}|{}|{}",
                element.role,
                element.name,
                element.description,
                element
                    .value
                    .map(|value| format!("{value:.6}"))
                    .unwrap_or_default(),
                element.value_text.clone().unwrap_or_default(),
                element.text.clone().unwrap_or_default(),
                element.actions.join(",")
            )
        })
        .collect()
}

/// Pick the action a `click(element=N)` means: an explicit click/press/activate
/// action, then `default.activate`, then a namespaced activate/click/press, then
/// toggle. A label's clipboard/selection editing actions are not clicks and must
/// not be invoked by accident; when nothing matches the caller gets
/// `a11y_no_action` and can use the window-rect pixel rung.
fn choose_activation_action(actions: &[String]) -> Option<usize> {
    let score = |name: &str| -> Option<u8> {
        let lower = name.to_ascii_lowercase();
        match lower.as_str() {
            "click" | "press" | "activate" | "toggle" | "invoke" | "open" => Some(0),
            "default.activate" => Some(1),
            _ if lower.ends_with(".activate")
                || lower.ends_with(".click")
                || lower.ends_with(".press") =>
            {
                Some(2)
            }
            _ if lower.contains("activate")
                || lower.contains("click")
                || lower.contains("press")
                || lower.contains("invoke") =>
            {
                Some(3)
            }
            _ if lower.contains("toggle") => Some(4),
            _ => None,
        }
    };
    actions
        .iter()
        .enumerate()
        .filter_map(|(index, name)| score(name).map(|rank| (rank, index)))
        .min()
        .map(|(_, index)| index)
}

#[derive(Debug, Clone)]
struct ResolvedElement {
    view_id: u32,
    window: WindowInfo,
    element: ElementInfo,
    token: String,
}

// ---------------------------------------------------------------------------
// Argument helpers

/// `set_value`'s value: a string for text/editable elements (and the foreground
/// fallback), or a number for Value-interface widgets. The string form is kept
/// for text writes; a numeric string is also offered to Value leaves.
fn set_value_parts(value: &Value) -> Result<(String, Option<f64>), ToolError> {
    match value {
        Value::String(text) => {
            let number = text
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|number| number.is_finite());
            Ok((text.clone(), number))
        }
        Value::Number(number) => {
            let number = number
                .as_f64()
                .filter(|number| number.is_finite())
                .ok_or_else(|| invalid("`value` must be a finite number or string"))?;
            Ok((number.to_string(), Some(number)))
        }
        _ => Err(invalid("`value` must be a string or number")),
    }
}

fn opt_string(args: &Map<String, Value>, key: &str) -> Result<Option<String>, ToolError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(invalid(format!("`{key}` must be a string"))),
    }
}

fn opt_bool(args: &Map<String, Value>, key: &str) -> Result<Option<bool>, ToolError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(invalid(format!("`{key}` must be a boolean"))),
    }
}

fn opt_f64(args: &Map<String, Value>, key: &str) -> Result<Option<f64>, ToolError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => number
            .as_f64()
            .map(Some)
            .ok_or_else(|| invalid(format!("`{key}` must be a number"))),
        Some(_) => Err(invalid(format!("`{key}` must be a number"))),
    }
}

fn req_f64(args: &Map<String, Value>, key: &str) -> Result<f64, ToolError> {
    opt_f64(args, key)?.ok_or_else(|| invalid(format!("`{key}` is required")))
}

fn opt_u64(args: &Map<String, Value>, key: &str) -> Result<Option<u64>, ToolError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => number
            .as_u64()
            .map(Some)
            .ok_or_else(|| invalid(format!("`{key}` must be a non-negative integer"))),
        Some(_) => Err(invalid(format!("`{key}` must be a non-negative integer"))),
    }
}

fn opt_u32(args: &Map<String, Value>, key: &str) -> Result<Option<u32>, ToolError> {
    match opt_u64(args, key)? {
        None => Ok(None),
        Some(value) => u32::try_from(value)
            .map(Some)
            .map_err(|_| invalid(format!("`{key}` is too large for a window id"))),
    }
}

fn opt_i32(args: &Map<String, Value>, key: &str) -> Result<Option<i32>, ToolError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => {
            let value = number
                .as_i64()
                .or_else(|| number.as_f64().filter(|f| f.is_finite()).map(|f| f as i64))
                .ok_or_else(|| invalid(format!("`{key}` must be an integer")))?;
            i32::try_from(value)
                .map(Some)
                .map_err(|_| invalid(format!("`{key}` is out of range")))
        }
        Some(_) => Err(invalid(format!("`{key}` must be an integer"))),
    }
}

fn capture_bound(
    args: &Map<String, Value>,
    key: &str,
    default: usize,
    limit: usize,
) -> Result<usize, ToolError> {
    match opt_u64(args, key)? {
        None => Ok(default),
        Some(value) => {
            if value > limit as u64 {
                return Err(invalid(format!(
                    "`{key}` must be between 0 and {limit}; got {value}"
                )));
            }
            Ok(value as usize)
        }
    }
}

/// Parse `capture`'s bounding knobs: `elements` (default true), `window`
/// filter (id, token, or app_id/title substring), `max_elements`, `max_text`
/// and `depth`.
fn parse_capture_options(args: &Map<String, Value>) -> Result<CaptureOptions, ToolError> {
    let enabled = opt_bool(args, "elements")?.unwrap_or(true);
    let bounds = A11yBounds {
        enabled,
        max_elements: capture_bound(
            args,
            "max_elements",
            MAX_A11Y_ELEMENTS,
            MAX_A11Y_ELEMENTS_LIMIT,
        )?,
        max_depth: capture_bound(args, "depth", MAX_A11Y_DEPTH, MAX_A11Y_DEPTH_LIMIT)?,
        max_text: capture_bound(args, "max_text", MAX_A11Y_TEXT, MAX_A11Y_TEXT_LIMIT)?,
    };
    let window = match args.get("window") {
        None | Some(Value::Null) => None,
        Some(Value::Number(number)) => {
            let id = number
                .as_u64()
                .and_then(|value| u32::try_from(value).ok())
                .ok_or_else(|| invalid("`window` id must be a non-negative integer"))?;
            Some(WindowFilter::Id(id))
        }
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return Err(invalid("`window` filter must not be empty"));
            }
            if let Some((_, id)) = parse_token(trimmed) {
                Some(WindowFilter::Id(id))
            } else if let Ok(id) = trimmed.parse::<u32>() {
                Some(WindowFilter::Id(id))
            } else {
                Some(WindowFilter::Text(trimmed.to_ascii_lowercase()))
            }
        }
        Some(_) => {
            return Err(invalid(
                "`window` must be a window id/token or an app_id/title string",
            ))
        }
    };
    Ok(CaptureOptions {
        bounds,
        window,
        summary: false,
    })
}

fn parse_capture_after(args: &Map<String, Value>) -> Result<CaptureAfter, ToolError> {
    match args.get("capture_after") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => Ok(CaptureAfter::Off),
        Some(Value::Bool(true)) => Ok(CaptureAfter::Diff),
        Some(Value::String(text)) => match text.as_str() {
            "summary" => Ok(CaptureAfter::Summary),
            "diff" => Ok(CaptureAfter::Diff),
            "full" => Ok(CaptureAfter::Full),
            other => Err(invalid(format!(
                "`capture_after` must be true/false or one of \"summary\", \"diff\", \"full\"; got `{other}`"
            ))),
        },
        Some(_) => Err(invalid(
            "`capture_after` must be a boolean or \"summary\", \"diff\" or \"full\"",
        )),
    }
}

struct WaitForSpec {
    events: Vec<String>,
    id: Option<u32>,
    timeout_ms: u64,
}

fn parse_wait_for_args(args: &Map<String, Value>) -> Result<WaitForSpec, ToolError> {
    let events: Vec<String> = match args.get("events") {
        None | Some(Value::Null) => vec!["view.focused".to_owned()],
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| invalid("`events` must be an array of event type strings"))
            })
            .collect::<Result<_, _>>()?,
        Some(_) => {
            return Err(invalid(
                "`events` must be an array of event type strings, e.g. [\"view.focused\"]",
            ))
        }
    };
    if events.is_empty() {
        return Err(invalid("`events` must name at least one event type"));
    }
    let id = opt_u32(args, "id")?;
    let timeout_ms = match opt_u64(args, "timeout_ms")? {
        None => 2000,
        Some(ms) if ms > MAX_WAIT_FOR_TIMEOUT_MS => {
            return Err(invalid(format!(
                "`timeout_ms` {ms} exceeds the {MAX_WAIT_FOR_TIMEOUT_MS} ms maximum; it is refused rather than silently clamped"
            )))
        }
        Some(ms) => ms,
    };
    Ok(WaitForSpec {
        events,
        id,
        timeout_ms,
    })
}

/// Missing-element lookup error: if the window's element list is empty because
/// the accessibility bridge degraded, keep that structured code instead of
/// hiding it behind `no_such_element`.
fn element_missing_error(view_id: u32, index: usize, window: &WindowInfo) -> ToolError {
    if window.elements.is_empty() {
        if let Some(code) = window.a11y_code {
            return ToolError::new(
                code,
                format!(
                    "window {view_id}'s element list is empty because the accessibility bridge \
                     degraded ({code}); use the window token for the pixel/foreground rung or \
                     capture again"
                ),
            );
        }
    }
    ToolError::new(
        "no_such_element",
        format!(
            "element {index} is not in window {view_id}'s element list ({} elements); capture again",
            window.elements.len()
        ),
    )
}

/// Derive an honest verdict from an after-capture. The focus verdict is kept
/// separate from the action's `effect`: focus that merely stayed on the target
/// was already there before the action, so it cannot confirm a no-op action.
fn verdict_from_focus(
    target: Option<u32>,
    focused_before: Option<u32>,
    after: Option<&Value>,
) -> (Option<Value>, &'static str) {
    let Some(target) = target else {
        return (None, "unverifiable");
    };
    let after_focused = after
        .and_then(|value| value.get("focused"))
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok());
    let (verdict, effect) = match (after_focused, focused_before) {
        (Some(after), Some(before)) if after == target && before == target => {
            ("already_focused", "unverifiable")
        }
        (Some(after), Some(before)) if after == target && before != target => {
            ("changed", "confirmed")
        }
        (Some(after), _) if after == target => ("unverifiable", "unverifiable"),
        (Some(_), Some(before)) if before == target => ("focus_lost", "unverifiable"),
        (Some(_), _) => ("suspected_noop", "suspected_noop"),
        (None, _) => ("unverifiable", "unverifiable"),
    };
    let changed =
        after_focused == Some(target) && focused_before.is_some_and(|before| before != target);
    (
        Some(json!({
            "target": target,
            "before": focused_before,
            "after": after_focused,
            "changed": changed,
            "verdict": verdict,
        })),
        effect,
    )
}

fn arg_present(args: &Map<String, Value>, key: &str) -> bool {
    matches!(args.get(key), Some(value) if !value.is_null())
}

fn present_keys(args: &Map<String, Value>, keys: &[&'static str]) -> Vec<&'static str> {
    keys.iter()
        .copied()
        .filter(|key| arg_present(args, key))
        .collect()
}

fn quoted_keys(keys: &[&str]) -> String {
    match keys {
        [] => String::new(),
        [one] => format!("`{one}`"),
        [first, second] => format!("`{first}` and `{second}`"),
        [rest @ .., last] => format!(
            "{}, and `{last}`",
            rest.iter()
                .map(|key| format!("`{key}`"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn reject_selector_arg(
    action: &str,
    args: &Map<String, Value>,
    key: &str,
    reason: &str,
) -> Result<(), ToolError> {
    if arg_present(args, key) {
        Err(invalid(format!(
            "`{action}` does not accept `{key}`: {reason}"
        )))
    } else {
        Ok(())
    }
}

fn validate_token_literal(token: &str) -> Result<(), ToolError> {
    if parse_token(token).is_none() {
        return Err(invalid(format!(
            "token `{token}` must look like sXXXXXXXX:ID (eight lowercase hex digits, a colon, \
             and the window id) from the latest capture"
        )));
    }
    Ok(())
}

fn validate_element_literal(token: &str) -> Result<(), ToolError> {
    if parse_element_token(token).is_none() {
        return Err(invalid(format!(
            "`element` token `{token}` must look like sXXXXXXXX:ID:eN from the latest capture"
        )));
    }
    Ok(())
}

/// Validate an `element` selector and return whether the action is taking the
/// AT-SPI element path. Element actions refuse pointer selectors (`button`,
/// `x`, `y`) and a string element token refuses a redundant `token`; an integer
/// index still accepts `token` because that names its window.
fn validate_element_choice(
    action: &str,
    args: &Map<String, Value>,
    allow_pointer_selectors: bool,
) -> Result<bool, ToolError> {
    let Some(value) = args.get("element") else {
        return Ok(false);
    };
    if value.is_null() {
        return Ok(false);
    }
    match value {
        Value::String(token) => {
            validate_element_literal(token)?;
            if let Some(token_arg) = opt_string(args, "token")? {
                return Err(invalid(format!(
                    "`{action}` with a string `element` token already names its window; omit \
                     `token` (got `{token_arg}`) — use the element token alone, or pass `element` \
                     as an integer index with `token`"
                )));
            }
        }
        Value::Number(number) => {
            if number
                .as_u64()
                .and_then(|value| usize::try_from(value).ok())
                .is_none()
            {
                return Err(invalid("`element` index must be a non-negative integer"));
            }
            if let Some(token) = opt_string(args, "token")? {
                validate_token_literal(&token)?;
            }
        }
        _ => {
            return Err(invalid(
                "`element` must be an element token string or an integer index",
            ))
        }
    }
    if !allow_pointer_selectors {
        let extra = present_keys(args, &["button", "x", "y"]);
        if !extra.is_empty() {
            return Err(invalid(format!(
                "`{action}` with `element` does not accept {}; element actions use the AT-SPI \
                 accessible, not pointer coordinates or buttons",
                quoted_keys(&extra)
            )));
        }
    }
    Ok(true)
}

/// Static per-action argument validation: selector conflicts, required fields,
/// and literal shapes are checked without touching the snapshot or the socket.
/// `run_steps` calls this for every step before executing any of them.
fn validate_action_arguments(action: &str, args: &Map<String, Value>) -> Result<(), ToolError> {
    match action {
        "click" => {
            if validate_element_choice("click", args, false)? {
                return Ok(());
            }
            let token = opt_string(args, "token")?;
            if let Some(token) = token.as_deref() {
                validate_token_literal(token)?;
                match (opt_f64(args, "x")?, opt_f64(args, "y")?) {
                    (Some(x), Some(y)) => {
                        if !x.is_finite() || !y.is_finite() {
                            return Err(invalid(format!(
                                "window-local click coordinates ({x}, {y}) must be finite numbers"
                            )));
                        }
                    }
                    (None, None) => {}
                    _ => return Err(invalid(
                        "click with a token needs both x and y (window-local pixels), or neither",
                    )),
                }
            } else {
                let x = req_f64(args, "x")?;
                let y = req_f64(args, "y")?;
                if !x.is_finite() || !y.is_finite() {
                    return Err(invalid("x and y must be finite layout coordinates"));
                }
            }
            let _ = button_code(args)?;
        }
        "scroll" => {
            reject_selector_arg(
                "scroll",
                args,
                "element",
                "scroll acts by window token or layout x/y, not by an AT-SPI element",
            )?;
            reject_selector_arg("scroll", args, "button", "button is only for click")?;
            let token = opt_string(args, "token")?;
            let x = opt_f64(args, "x")?;
            let y = opt_f64(args, "y")?;
            if let Some(token) = token.as_deref() {
                if x.is_some() || y.is_some() {
                    let extra = present_keys(args, &["x", "y"]);
                    return Err(invalid(format!(
                        "`scroll` with `token` does not accept {}; pass a window token alone or \
                         layout x/y without a token",
                        quoted_keys(&extra)
                    )));
                }
                validate_token_literal(token)?;
            } else {
                match (x, y) {
                    (Some(x), Some(y)) => {
                        if !x.is_finite() || !y.is_finite() {
                            return Err(invalid("x and y must be finite layout coordinates"));
                        }
                    }
                    (None, None) => {}
                    _ => return Err(invalid("scroll needs both x and y, or neither")),
                }
            }
            let dx = opt_i32(args, "dx")?.unwrap_or(0);
            let dy = opt_i32(args, "dy")?.unwrap_or(0);
            if dx == 0 && dy == 0 {
                return Err(invalid("scroll needs dx or dy (wheel notches)"));
            }
        }
        "type" => {
            let has_element = validate_element_choice("type", args, false)?;
            let text =
                opt_string(args, "text")?.ok_or_else(|| invalid("`text` is required for type"))?;
            if has_element {
                let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
                if normalized.chars().count() > MAX_TYPE_CHARS {
                    return Err(invalid(format!(
                        "`text` is longer than {MAX_TYPE_CHARS} characters"
                    )));
                }
            } else {
                reject_selector_arg(
                    "type",
                    args,
                    "x",
                    "type acts by window token or the current keyboard focus, not pixel coordinates",
                )?;
                reject_selector_arg(
                    "type",
                    args,
                    "y",
                    "type acts by window token or the current keyboard focus, not pixel coordinates",
                )?;
                reject_selector_arg("type", args, "button", "button is only for click")?;
                if let Some(token) = opt_string(args, "token")? {
                    validate_token_literal(&token)?;
                }
                let _ = type_messages(&text)?;
            }
        }
        "key" => {
            reject_selector_arg(
                "key",
                args,
                "element",
                "key acts by window token or the current keyboard focus, not an AT-SPI element",
            )?;
            reject_selector_arg(
                "key",
                args,
                "x",
                "key acts by window token or the current keyboard focus, not pixel coordinates",
            )?;
            reject_selector_arg(
                "key",
                args,
                "y",
                "key acts by window token or the current keyboard focus, not pixel coordinates",
            )?;
            reject_selector_arg("key", args, "button", "button is only for click")?;
            let chord = opt_string(args, "key")?
                .ok_or_else(|| invalid("`key` is required for key (e.g. Return, ctrl+shift+t)"))?;
            let _ = chord_messages(&chord)?;
            if let Some(token) = opt_string(args, "token")? {
                validate_token_literal(&token)?;
            }
        }
        "set_value" => {
            let has_element = validate_element_choice("set_value", args, false)?;
            reject_selector_arg(
                "set_value",
                args,
                "x",
                "set_value takes no pixel coordinates",
            )?;
            reject_selector_arg(
                "set_value",
                args,
                "y",
                "set_value takes no pixel coordinates",
            )?;
            reject_selector_arg("set_value", args, "button", "button is only for click")?;
            if !has_element {
                let token = opt_string(args, "token")?
                    .ok_or_else(|| invalid("`token` or `element` is required for set_value"))?;
                validate_token_literal(&token)?;
            }
            let value_arg = args
                .get("value")
                .ok_or_else(|| invalid("`value` is required for set_value"))?;
            let _ = set_value_parts(value_arg)?;
        }
        "move" => {
            reject_selector_arg(
                "move",
                args,
                "token",
                "move takes layout x/y only and does not target a window",
            )?;
            reject_selector_arg(
                "move",
                args,
                "element",
                "move is pointer motion only and does not act on an element",
            )?;
            reject_selector_arg("move", args, "button", "move is pointer motion only")?;
            let x = req_f64(args, "x")?;
            let y = req_f64(args, "y")?;
            if !x.is_finite() || !y.is_finite() {
                return Err(invalid("x and y must be finite layout coordinates"));
            }
        }
        "wait_for" => {
            reject_selector_arg(
                "wait_for",
                args,
                "token",
                "wait_for filters events by `id`, not by a window token",
            )?;
            reject_selector_arg(
                "wait_for",
                args,
                "element",
                "wait_for observes broadcasts and does not act on an element",
            )?;
            reject_selector_arg("wait_for", args, "x", "wait_for takes no coordinates")?;
            reject_selector_arg("wait_for", args, "y", "wait_for takes no coordinates")?;
            reject_selector_arg("wait_for", args, "button", "wait_for takes no button")?;
            let _ = parse_wait_for_args(args)?;
        }
        _ => {}
    }
    Ok(())
}

fn button_code(args: &Map<String, Value>) -> Result<u32, ToolError> {
    match args.get("button") {
        None | Some(Value::Null) => Ok(272),
        Some(Value::String(name)) => match name.as_str() {
            "left" => Ok(272),
            "right" => Ok(273),
            "middle" => Ok(274),
            other => Err(invalid(format!(
                "unknown button `{other}`; use left, right or middle"
            ))),
        },
        Some(Value::Number(number)) => number
            .as_u64()
            .and_then(|v| u32::try_from(v).ok())
            .ok_or_else(|| invalid("`button` number must be an evdev code")),
        Some(_) => Err(invalid(
            "`button` must be left, right, middle or an evdev code",
        )),
    }
}

// ---------------------------------------------------------------------------
// Keys and text, mirroring data/shell/osk.js's keysym mapping

const RETURN_KEYSYM: u32 = 0xff0d;
const TAB_KEYSYM: u32 = 0xff09;
const SHIFT_KEYSYM: u32 = 0xffe1;
const CTRL_KEYSYM: u32 = 0xffe3;
const ALT_KEYSYM: u32 = 0xffe9;
const SUPER_KEYSYM: u32 = 0xffeb;

fn osk(keysym: u32, pressed: bool) -> Value {
    json!({"type": "osk.key", "keysym": keysym, "pressed": pressed})
}

fn tap(keysym: u32, out: &mut Vec<Value>) {
    out.push(osk(keysym, true));
    out.push(osk(keysym, false));
}

/// The base keysym and Shift wrap one character needs, or `None` for a control
/// character. The shifted pairs are the US layout's, the same table
/// `data/shell/osk.js` and the dsh plugin's keys.mjs use.
fn char_stroke(ch: char) -> Option<(u32, bool)> {
    let shifted = match ch {
        '~' => Some('`'),
        '!' => Some('1'),
        '@' => Some('2'),
        '#' => Some('3'),
        '$' => Some('4'),
        '%' => Some('5'),
        '^' => Some('6'),
        '&' => Some('7'),
        '*' => Some('8'),
        '(' => Some('9'),
        ')' => Some('0'),
        '_' => Some('-'),
        '+' => Some('='),
        '{' => Some('['),
        '}' => Some(']'),
        '|' => Some('\\'),
        ':' => Some(';'),
        '"' => Some('\''),
        '<' => Some(','),
        '>' => Some('.'),
        '?' => Some('/'),
        _ => None,
    };
    if let Some(base) = shifted {
        return Some((base as u32, true));
    }
    if ch.is_ascii_uppercase() {
        return Some((ch.to_ascii_lowercase() as u32, true));
    }
    let code = ch as u32;
    if code == 0x20 || (0x20 < code && code <= 0x7e) {
        return Some((code, false));
    }
    if code >= 0xa0 {
        return Some((0x0100_0000 + code, false));
    }
    None
}

fn code_point_name(ch: char) -> String {
    format!("U+{:04X}", ch as u32)
}

fn type_messages(text: &str) -> Result<Vec<Value>, ToolError> {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    if normalized.chars().count() > MAX_TYPE_CHARS {
        return Err(invalid(format!(
            "`text` is longer than {MAX_TYPE_CHARS} characters"
        )));
    }
    let mut messages = Vec::new();
    for ch in normalized.chars() {
        if ch == '\n' {
            tap(RETURN_KEYSYM, &mut messages);
            continue;
        }
        if ch == '\t' {
            tap(TAB_KEYSYM, &mut messages);
            continue;
        }
        let (keysym, shift) = char_stroke(ch).ok_or_else(|| {
            invalid(format!(
                "cannot type {} — it is a control character, and only \\n and \\t are keystrokes",
                code_point_name(ch)
            ))
        })?;
        if shift {
            messages.push(osk(SHIFT_KEYSYM, true));
            tap(keysym, &mut messages);
            messages.push(osk(SHIFT_KEYSYM, false));
        } else {
            tap(keysym, &mut messages);
        }
    }
    Ok(messages)
}

fn named_keysym(name: &str) -> Option<u32> {
    match name.to_ascii_lowercase().as_str() {
        "backspace" => Some(0xff08),
        "tab" => Some(TAB_KEYSYM),
        "return" | "enter" => Some(RETURN_KEYSYM),
        "escape" | "esc" => Some(0xff1b),
        "insert" => Some(0xff63),
        "delete" => Some(0xffff),
        "home" => Some(0xff50),
        "end" => Some(0xff57),
        "pageup" | "prior" => Some(0xff55),
        "pagedown" | "next" => Some(0xff56),
        "left" => Some(0xff51),
        "up" => Some(0xff52),
        "right" => Some(0xff53),
        "down" => Some(0xff54),
        "space" => Some(0x20),
        "f1" => Some(0xffbe),
        "f2" => Some(0xffbf),
        "f3" => Some(0xffc0),
        "f4" => Some(0xffc1),
        "f5" => Some(0xffc2),
        "f6" => Some(0xffc3),
        "f7" => Some(0xffc4),
        "f8" => Some(0xffc5),
        "f9" => Some(0xffc6),
        "f10" => Some(0xffc7),
        "f11" => Some(0xffc8),
        "f12" => Some(0xffc9),
        _ => None,
    }
}

fn modifier_keysym(name: &str) -> Option<u32> {
    match name {
        "ctrl" | "control" => Some(CTRL_KEYSYM),
        "alt" => Some(ALT_KEYSYM),
        "shift" => Some(SHIFT_KEYSYM),
        "super" | "meta" | "logo" | "cmd" | "win" => Some(SUPER_KEYSYM),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq)]
enum WindowSelector {
    Token(String),
    Id(u32),
}

/// Parse the screenshot-only `output`/`screen` selection. `screen` is accepted
/// as an alias for `output` so either spelling reaches the same grim `-o`.
fn screenshot_output(args: &Map<String, Value>) -> Result<Option<String>, ToolError> {
    let output = opt_string(args, "output")?;
    let screen = opt_string(args, "screen")?;
    let chosen =
        match (output, screen) {
            (Some(a), Some(b)) if a.trim() != b.trim() => return Err(invalid(
                "`output` and `screen` are aliases for the same selection; pass one output name",
            )),
            (Some(a), _) | (_, Some(a)) => Some(a),
            (None, None) => None,
        };
    let Some(name) = chosen else {
        return Ok(None);
    };
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(invalid("`output` must be a non-empty output name"));
    }
    if trimmed.starts_with('-') || trimmed.chars().any(char::is_control) {
        return Err(invalid(format!(
            "`output` `{trimmed}` is not a valid output name"
        )));
    }
    Ok(Some(trimmed.to_owned()))
}

/// Parse screenshot window selection: `window` (token string or integer id),
/// `window_id` (integer id alias), or `token` (window token alias). Selectors
/// naming the same target are harmless; two different ones are refused rather
/// than guessed.
fn screenshot_window_selector(
    args: &Map<String, Value>,
) -> Result<Option<WindowSelector>, ToolError> {
    let window = match args.get("window") {
        None | Some(Value::Null) => None,
        Some(Value::String(token)) => Some(WindowSelector::Token(token.clone())),
        Some(Value::Number(number)) => {
            let id = number
                .as_u64()
                .and_then(|value| u32::try_from(value).ok())
                .ok_or_else(|| {
                    invalid("`window` as a number must be a non-negative integer window id")
                })?;
            Some(WindowSelector::Id(id))
        }
        Some(_) => {
            return Err(invalid(
                "`window` must be a window token string or a window id integer",
            ))
        }
    };
    let window_id_alias = opt_u32(args, "window_id")?.map(WindowSelector::Id);
    let token_alias = opt_string(args, "token")?.map(WindowSelector::Token);
    let mut chosen: Option<WindowSelector> = None;
    for candidate in [window, window_id_alias, token_alias].into_iter().flatten() {
        if let Some(previous) = &chosen {
            if *previous != candidate {
                return Err(invalid(
                    "`window`, `window_id` and `token` name different windows; pass one selector",
                ));
            }
        } else {
            chosen = Some(candidate);
        }
    }
    Ok(chosen)
}

/// Parse the relative screenshot scale. Only downscaling is accepted: 1.0 is
/// the unscaled capture, and values in (0.0, 1.0) ask grim for a smaller image
/// with the aspect ratio preserved.
fn screenshot_scale(args: &Map<String, Value>) -> Result<Option<f64>, ToolError> {
    let Some(scale) = opt_f64(args, "scale")? else {
        return Ok(None);
    };
    if !scale.is_finite() || scale <= 0.0 || scale > 1.0 {
        return Err(invalid(
            "`scale` must be a number in (0.0, 1.0] (1.0 is the unscaled capture)",
        ));
    }
    Ok(Some(scale))
}

/// Resolve a screenshot window selector against the latest capture, without
/// connecting: a screenshot with no selector must open no control socket, and
/// a selector with no capture is refused as stale_token just like an action.
fn resolve_screenshot_window(
    bridge: &Bridge,
    selector: &WindowSelector,
) -> Result<(u32, Rect), ToolError> {
    let (view_id, window) = match selector {
        WindowSelector::Token(token) => bridge.resolve_token(token)?,
        WindowSelector::Id(id) => {
            let snapshot = bridge.current.as_ref().ok_or_else(|| {
                ToolError::new(
                    "stale_token",
                    "no capture has been taken yet; call capture first",
                )
            })?;
            let window = snapshot.windows.get(id).cloned().ok_or_else(|| {
                ToolError::new(
                    "no_such_view",
                    format!(
                        "window {id} is not in snapshot {}; capture again",
                        snapshot.id()
                    ),
                )
            })?;
            (*id, window)
        }
    };
    let rect = window.rect.ok_or_else(|| {
        ToolError::new(
            "no_rect",
            format!(
                "window {view_id} has no placed rect in the snapshot; the shell has not laid \
                 it out yet — wait and capture again"
            ),
        )
    })?;
    if rect.width <= 0 || rect.height <= 0 {
        return Err(ToolError::new(
            "no_rect",
            format!(
                "window {view_id} has an empty placed rect ({}x{})",
                rect.width, rect.height
            ),
        ));
    }
    Ok((view_id, rect))
}

/// One chord into its canonical spelling and `osk.key` messages. Modifiers
/// press in canonical order (ctrl, alt, shift, super), the key taps, and the
/// modifiers release in reverse.
fn chord_messages(chord: &str) -> Result<(String, Vec<Value>), ToolError> {
    let parts: Vec<&str> = chord
        .split('+')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    let Some((key_token, modifiers)) = parts.split_last() else {
        return Err(invalid(
            "a chord needs a key — try `Return`, `Escape`, `a`, or `ctrl+a`",
        ));
    };
    let mut held: BTreeSet<u32> = BTreeSet::new();
    for modifier in modifiers {
        let lower = modifier.to_ascii_lowercase();
        let keysym = modifier_keysym(&lower).ok_or_else(|| {
            invalid(format!(
                "unknown modifier `{modifier}` in `{chord}` — the modifiers are ctrl, alt, shift and super"
            ))
        })?;
        held.insert(keysym);
    }
    let keysym = if key_token.chars().count() == 1 {
        let ch = key_token.chars().next().expect("one character");
        let (keysym, shift) = char_stroke(ch).ok_or_else(|| {
            invalid(format!(
                "cannot press {} — it is a control character",
                code_point_name(ch)
            ))
        })?;
        if shift {
            held.insert(SHIFT_KEYSYM);
        }
        keysym
    } else {
        named_keysym(key_token).ok_or_else(|| {
            invalid(format!(
                "unknown key `{key_token}` — use a single character, or a name like \
                 Return, Escape, Tab, Backspace, Delete, Home, End, PageUp, PageDown, \
                 Left, Up, Right, Down, Space or F1–F12"
            ))
        })?
    };
    let order = [CTRL_KEYSYM, ALT_KEYSYM, SHIFT_KEYSYM, SUPER_KEYSYM];
    let active: Vec<u32> = order
        .into_iter()
        .filter(|keysym| held.contains(keysym))
        .collect();
    let mut messages = Vec::new();
    for &modifier in &active {
        messages.push(osk(modifier, true));
    }
    tap(keysym, &mut messages);
    for &modifier in active.iter().rev() {
        messages.push(osk(modifier, false));
    }
    let names: Vec<&str> = active
        .iter()
        .map(|keysym| match *keysym {
            CTRL_KEYSYM => "ctrl",
            ALT_KEYSYM => "alt",
            SHIFT_KEYSYM => "shift",
            _ => "super",
        })
        .collect();
    let canonical = if names.is_empty() {
        (*key_token).to_owned()
    } else {
        format!("{}+{}", names.join("+"), key_token)
    };
    Ok((canonical, messages))
}

// ---------------------------------------------------------------------------
// Screenshot: grim fallback (documented in the module header)

fn png_dimensions(bytes: &[u8]) -> (Option<u32>, Option<u32>) {
    const SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    if bytes.len() < 24 || &bytes[..8] != SIGNATURE {
        return (None, None);
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    (Some(width), Some(height))
}

fn take_screenshot(
    bridge: &Bridge,
    args: &Map<String, Value>,
) -> Result<(Value, String), ToolError> {
    let selection = screenshot_output(args)?;
    let selector = screenshot_window_selector(args)?;
    let scale = screenshot_scale(args)?;
    if selection.is_some() && selector.is_some() {
        return Err(invalid(
            "`output` and `window` select different screenshot targets; pass one, or neither \
             for the full desktop",
        ));
    }
    let window = match selector {
        Some(selector) => Some(resolve_screenshot_window(bridge, &selector)?),
        None => None,
    };
    let grim = std::env::var("VIEWPORT_MCP_GRIM")
        .ok()
        .filter(|value| !value.is_empty())
        .or_else(|| {
            std::env::var("MCP_VIEWPORT_GRIM")
                .ok()
                .filter(|value| !value.is_empty())
        })
        .unwrap_or_else(|| "grim".to_owned());
    let mut command = Command::new(&grim);
    command
        .args(["-t", "png", "-"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(output) = &selection {
        command.args(["-o", output]);
    }
    if let Some((_, rect)) = &window {
        command.args([
            "-g",
            &format!("{},{} {}x{}", rect.x, rect.y, rect.width, rect.height),
        ]);
    }
    if let Some(scale) = scale {
        if scale < 1.0 {
            command.args(["-s", &format!("{scale}")]);
        }
    }

    // Harnesses launched from a service have no Wayland variables, but the
    // compositor's socket name carries the display it listens on; recovering it
    // here keeps the fix inside this server, as the Node transport did.
    let runtime = match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(dir) => Some(PathBuf::from(dir)),
        None => {
            // SAFETY: getuid has no preconditions and no side effects.
            let uid = unsafe { libc::getuid() };
            let dir = PathBuf::from(format!("/run/user/{uid}"));
            command.env("XDG_RUNTIME_DIR", &dir);
            Some(dir)
        }
    };
    if std::env::var_os("WAYLAND_DISPLAY").is_none() {
        if let Some(dir) = &runtime {
            if let Ok(entries) = std::fs::read_dir(dir) {
                let mut sockets: Vec<String> = entries
                    .flatten()
                    .filter_map(|entry| entry.file_name().into_string().ok())
                    .filter(|name| name.starts_with("viewport-wayland-") && name.ends_with(".sock"))
                    .collect();
                sockets.sort();
                if let Some(first) = sockets.first() {
                    let display = first
                        .trim_start_matches("viewport-")
                        .trim_end_matches(".sock");
                    command.env("WAYLAND_DISPLAY", display);
                }
            }
        }
    }

    let output = command.output().map_err(|error| {
        ToolError::new(
            "screenshot_failed",
            format!(
                "could not run grim (`{grim}`): {error}; put grim on PATH or set \
                 VIEWPORT_MCP_GRIM"
            ),
        )
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(ToolError::new(
            "screenshot_failed",
            format!("grim failed ({}): {}", output.status, stderr.trim()),
        ));
    }
    let bytes = output.stdout;
    if bytes.is_empty() {
        return Err(ToolError::new(
            "screenshot_failed",
            "grim produced no image bytes",
        ));
    }
    let (width, height) = png_dimensions(&bytes);
    let data = base64::engine::general_purpose::STANDARD.encode(&bytes);
    let mut meta = json!({
        "ok": true,
        "action": "screenshot",
        "via": "grim",
        "grim": grim,
        "bytes": bytes.len(),
        "width": width,
        "height": height,
        "note": "grim is the documented per-image fallback spawn; capture and actions stay on the one control-socket connection",
    });
    if let Some(output) = &selection {
        meta["output"] = json!(output);
    }
    if let Some((window_id, rect)) = &window {
        meta["window"] = json!(window_id);
        meta["window_rect"] = rect.to_json();
    }
    if let Some(scale) = scale {
        meta["scale"] = json!(scale);
    }
    Ok((meta, data))
}

// ---------------------------------------------------------------------------
// MCP JSON-RPC over stdio

fn tool_schema() -> Value {
    json!({
        "name": TOOL_NAME,
        "description": "Persistent Viewport computer-use bridge: capture returns a snapshot_id, the focused window id, an opaque per-window token (sXXXXXXXX:ID) for every mapped window, and each window's AT-SPI elements with tokens (sXXXXXXXX:ID:eN) plus structured degradation codes when no a11y bus/app is present; capture accepts bounding knobs (elements, window, max_elements, max_text, depth) and pretty=true for indented JSON (compact JSON is the default); click/scroll/type/key/set_value act by window token (seat injection: path foreground/pixel, verified=false) or by `element` on the AT-SPI accessible in the background (path=ax, verified=true/effect=confirmed only after AX read-back); on click with a window token, `x`/`y` are window-local pixels from the window rect's top-left, and omitting both clicks the window centre; a tokenless pixel click resolves and focuses the window under (x, y); per-action selectors are validated (conflicting or unsupported selectors are refused as invalid_argument instead of ignored); seat actions report a separate `focus` verdict so an already-focused target is unverifiable, not confirmed; capture_after=true embeds a diff capture in the same call, or pass \"summary\", \"diff\" or \"full\"; wait_for waits on view.focused/added/props with a timeout (refusing values above 60000 ms) and prefers the newest backlog match; run_steps validates every step before executing any and rejects step-level capture_after; screenshot captures the desktop, one `output`, one captured `window`'s rect, or a scaled image with `scale` in (0.0, 1.0]. A token from an earlier capture is refused as stale_token: re-capture (or use the after_capture tokens) before the next token action.",
        "inputSchema": {
            "type": "object",
            "additionalProperties": false,
            "required": ["action"],
            "properties": {
                "action": {
                    "type": "string",
                    "enum": [
                        "capture", "screenshot", "click", "scroll", "type", "key",
                        "set_value", "wait_for", "run_steps", "move"
                    ],
                    "description": "Which action to take."
                },
                "token": {
                    "type": "string",
                    "description": "Opaque per-window token `sXXXXXXXX:ID` from the latest capture (click/scroll/type/key/set_value/move, or an alias for `window` on screenshot). Expired tokens are refused with code stale_token. For `element` as an integer index, names the window whose element list index refers to. For click, optional `x`/`y` are pixels relative to this window's placed rect (top-left origin); omit both to click its centre. Scroll refuses token together with x/y; move and key reject a token or element where unsupported."
                },
                "output": {
                    "type": "string",
                    "description": "For screenshot: capture only this output/screen by name (the `output` field of a window from capture, or `output.query`); `screen` is accepted as an alias. Omit for the full desktop. Mutually exclusive with `window`."
                },
                "screen": {
                    "type": "string",
                    "description": "Alias for `output` on screenshot: capture only this output/screen by name."
                },
                "window_id": {
                    "type": "integer",
                    "description": "For screenshot: alias for `window` as an integer window id from the latest capture."
                },
                "scale": {
                    "type": "number",
                    "description": "For screenshot: relative scale factor in (0.0, 1.0] for the returned image (1.0 = unscaled capture; smaller values downscale, preserving aspect ratio) to save tokens/bandwidth."
                },
                "element": {
                    "type": ["string", "integer"],
                    "description": "For click/set_value/type: an AT-SPI element selector from the latest capture. Either an element token `sXXXXXXXX:ID:eN`, or an integer index N (with `token` naming the window, unless the snapshot has one window). Acts in the background via AT-SPI (path=ax) with read-back verification; stale tokens are refused with stale_token, unknown indices with no_such_element unless the window's element list is empty from an accessibility degradation, in which case that code (a11y_unavailable/a11y_no_app/a11y_no_pid) is preserved. A string element token refuses a redundant `token`, and element-path click/type/set_value refuse `button`/`x`/`y`."
                },
                "since": {
                    "type": "string",
                    "description": "For capture: a snapshot_id from an earlier capture, returning only windows added or changed (and removed ids) as a delta read; unchanged windows are omitted and their cached elements reused. Unknown/expired ids are refused with stale_snapshot."
                },
                "pretty": {
                    "type": "boolean",
                    "description": "Pretty-print the tool result JSON with indentation; default false (compact single-line JSON)."
                },
                "elements": {
                    "type": "boolean",
                    "description": "For capture: walk and include each window's AT-SPI elements (default true). false skips the accessibility walk and returns empty element lists."
                },
                "window": {
                    "type": ["string", "integer"],
                    "description": "For capture: bound the response and AT-SPI walk to windows matching this filter: a window id (integer or numeric/token string) or an app_id/title substring. For screenshot: capture only this window's placed rect — either a window token `sXXXXXXXX:ID` or an integer window id from the latest capture (`window_id` and `token` are accepted as aliases); requires a prior capture in this session and expires with its snapshot (stale_token). Mutually exclusive with `output`."
                },
                "max_elements": {
                    "type": "integer",
                    "description": "For capture: maximum AT-SPI elements per window (default 256, ceiling 10000). Truncation sets elements_truncated: true and elements_count."
                },
                "max_text": {
                    "type": "integer",
                    "description": "For capture: maximum characters read for an element's Text content (default 4096, ceiling 65536)."
                },
                "depth": {
                    "type": "integer",
                    "description": "For capture: maximum AT-SPI tree depth to walk (default 16, ceiling 64)."
                },
                "x": { "type": "number", "description": "Layout x in pixels for move/click/scroll without a token. With `token` on click, window-local x inside that window's placed rect (requires `y`; omit both to click the centre). A tokenless click focuses the window under (x, y) when the snapshot has one." },
                "y": { "type": "number", "description": "Layout y in pixels for move/click/scroll without a token. With `token` on click, window-local y inside that window's placed rect (requires `x`; omit both to click the centre). A tokenless click focuses the window under (x, y) when the snapshot has one." },
                "button": {
                    "type": "string",
                    "enum": ["left", "right", "middle"],
                    "description": "Mouse button for click only; defaults to left. Refused on element-path clicks and non-click actions."
                },
                "dx": { "type": "number", "description": "Wheel notches to the right (negative: left), for scroll." },
                "dy": { "type": "number", "description": "Wheel notches up (negative: down), for scroll." },
                "text": { "type": "string", "description": "Text to type for type; newlines are Return and tabs are Tab. With a token, focuses that window first." },
                "key": { "type": "string", "description": "Key or chord for key: Return, Escape, F5, a single character, or modifiers joined with + (ctrl+alt+t). With a token, focuses that window first." },
                "value": { "type": ["string", "number"], "description": "For set_value: with `element` writes EditableText.SetTextContents (string) or Value.CurrentValue (number/numeric string) and verifies by AX read-back; with only `token` falls back to focusing the window, ctrl+a, and typing the value on the foreground seat rung (verified=false)." },
                "capture_after": {
                    "type": ["boolean", "string"],
                    "enum": [true, false, "summary", "diff", "full"],
                    "description": "For click/scroll/type/key/set_value/move: embed a post-action capture under `after_capture` and derive the verdict from it. true (or \"diff\") runs a compact delta; \"summary\" is a lightweight metadata-only delta with no elements; \"full\" runs a full capture. The result carries a separate `focus` verdict (changed/already_focused/focus_lost/suspected_noop/unverifiable); an already-focused target leaves `effect: unverifiable` rather than claiming confirmed."
                },
                "events": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "For wait_for: event types to wait for (default [\"view.focused\"]), e.g. view.added, view.props."
                },
                "id": { "type": "integer", "description": "For wait_for: only match events carrying this window id." },
                "timeout_ms": { "type": "integer", "description": "For wait_for: timeout in milliseconds (default 2000, max 60000). Values above 60000 are refused with invalid_argument instead of silently clamped." },
                "steps": {
                    "type": "array",
                    "items": { "type": "object" },
                    "description": "For run_steps: 1..=64 step objects, each {action, ...args of that action}. Every step is validated before any runs; a malformed/unsupported/conflicting step or a step-level capture_after is refused with no earlier side effects. Runs in order, stops at the first runtime failure, and appends one trailing diff observe."
                }
            }
        }
    })
}

fn tool_text_result(text: &str, is_error: bool) -> Value {
    let mut content = Map::new();
    content.insert("content".into(), json!([{"type": "text", "text": text}]));
    if is_error {
        content.insert("isError".into(), json!(true));
    }
    Value::Object(content)
}

/// Compact JSON is the default tool payload: the bridge emits large capture
/// structures and pretty indentation multiplies their byte size. Callers that
/// want indented JSON pass `pretty: true`.
fn serialize_json(value: &Value, pretty: bool) -> String {
    if pretty {
        serde_json::to_string_pretty(value)
    } else {
        serde_json::to_string(value)
    }
    .unwrap_or_else(|_| value.to_string())
}

fn tool_error_result(error: &ToolError, pretty_output: bool) -> Value {
    tool_text_result(&serialize_json(&error.json(), pretty_output), true)
}

fn tool_result(error: &Result<Value, ToolError>, pretty_output: bool) -> Value {
    match error {
        Ok(value) => {
            let is_error = value.get("ok").and_then(Value::as_bool) == Some(false);
            tool_text_result(&serialize_json(value, pretty_output), is_error)
        }
        Err(error) => tool_error_result(error, pretty_output),
    }
}

fn call_tool(bridge: &mut Bridge, params: &Value) -> Value {
    let name = params.get("name").and_then(Value::as_str).unwrap_or("");
    if name != TOOL_NAME {
        return tool_error_result(
            &ToolError::new(
                "unknown_tool",
                format!("this server exposes one tool, `{TOOL_NAME}`, not `{name}`"),
            ),
            false,
        );
    }
    let arguments = match params.get("arguments") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(map)) => map.clone(),
        Some(_) => return tool_error_result(&invalid("`arguments` must be an object"), false),
    };
    let pretty_output = match arguments.get("pretty") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(_) => return tool_error_result(&invalid("`pretty` must be a boolean"), false),
    };
    let action = match arguments.get("action").and_then(Value::as_str) {
        Some(action) => action.to_owned(),
        None => {
            return tool_error_result(
                &invalid("`action` is required and must be a string"),
                pretty_output,
            )
        }
    };
    let outcome: Result<Value, ToolError> = match action.as_str() {
        "screenshot" => match take_screenshot(bridge, &arguments) {
            Ok((meta, data)) => {
                return json!({
                    "content": [
                        { "type": "text", "text": serialize_json(&meta, pretty_output) },
                        { "type": "image", "data": data, "mimeType": "image/png" },
                    ]
                })
            }
            Err(error) => Err(error),
        },
        "capture" => bridge.capture_action(&arguments),
        "wait_for" => bridge.wait_for(&arguments),
        "run_steps" => bridge.run_steps(&arguments),
        "click" | "scroll" | "type" | "key" | "set_value" | "move" => {
            bridge.perform_action(&action, &arguments, true)
        }
        other => Err(ToolError::new(
            "unsupported_action",
            format!(
                "unknown action `{other}`; expected capture, screenshot, click, scroll, \
                 type, key, set_value, wait_for, run_steps or move"
            ),
        )),
    };
    tool_result(&outcome, pretty_output)
}

fn handle_message(bridge: &mut Bridge, message: Value) -> Option<Value> {
    if let Value::Array(items) = message {
        let responses: Vec<Value> = items
            .into_iter()
            .filter_map(|item| handle_message(bridge, item))
            .collect();
        return (!responses.is_empty()).then_some(Value::Array(responses));
    }
    let object = message.as_object()?;
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return None;
    }
    let method = object.get("method").and_then(Value::as_str)?;
    if method == "notifications/cancelled" || method.starts_with("notifications/") {
        return None;
    }
    let id = object.get("id").cloned()?;
    let params = object.get("params").cloned().unwrap_or(Value::Null);
    let outcome: Result<Value, (i64, String)> = match method {
        "initialize" => {
            let protocol = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(PROTOCOL_VERSION);
            Ok(json!({
                "protocolVersion": protocol,
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": { "name": SERVER_NAME, "version": SERVER_VERSION },
                "instructions": INSTRUCTIONS,
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": [tool_schema()] })),
        "tools/call" => Ok(call_tool(bridge, &params)),
        "resources/list" => Ok(json!({ "resources": [] })),
        "prompts/list" => Ok(json!({ "prompts": [] })),
        _ => Err((-32601, format!("Method not found: {method}"))),
    };
    Some(match outcome {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err((code, message)) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message },
        }),
    })
}

/// `viewport mcp`, from `main`. Returns the process's exit status.
pub fn main(args: &[String]) -> i32 {
    let mut socket_override: Option<PathBuf> = None;
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        index += 1;
        match arg {
            "-h" | "--help" => {
                print!("{USAGE}");
                let _ = std::io::stdout().flush();
                return 0;
            }
            "--socket" => {
                let Some(value) = args.get(index) else {
                    eprintln!("viewport mcp: --socket needs a path");
                    return 2;
                };
                index += 1;
                socket_override = Some(PathBuf::from(value));
            }
            other => {
                eprintln!("viewport mcp: unknown argument `{other}`");
                eprintln!("try `viewport mcp --help`");
                return 2;
            }
        }
    }

    let mut bridge = Bridge::new(socket_override);
    let stdin = std::io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let response = match serde_json::from_str::<Value>(trimmed) {
                    Ok(message) => handle_message(&mut bridge, message),
                    Err(error) => Some(json!({
                        "jsonrpc": "2.0",
                        "id": null,
                        "error": { "code": -32700, "message": format!("Parse error: {error}") },
                    })),
                };
                if let Some(response) = response {
                    if writeln!(out, "{response}").is_err() || out.flush().is_err() {
                        // The client hung up its side of the pipe; that is the
                        // normal way an MCP stdio server is stopped.
                        return 0;
                    }
                }
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_follow_the_documented_shape() {
        assert_eq!(parse_snapshot_id("s01a2b3c4"), Some(0x01a2_b3c4));
        assert_eq!(parse_token("s01a2b3c4:12"), Some((0x01a2_b3c4, 12)));
        assert_eq!(
            parse_element_token("s01a2b3c4:12:e7"),
            Some((0x01a2_b3c4, 12, 7))
        );
        // Uppercase hex, missing digits, extra fields and empty ids are refused.
        assert_eq!(parse_snapshot_id("s01A2B3C4"), None);
        assert_eq!(parse_snapshot_id("s1a2b3c"), None);
        assert_eq!(parse_snapshot_id("s01a2b3c45"), None);
        assert_eq!(parse_token("s01a2b3c4:"), None);
        assert_eq!(parse_token("s01a2b3c4:x"), None);
        assert_eq!(parse_token("1a2b3c4:12"), None);
        assert_eq!(parse_token("s01a2b3c4:12:3"), None);
        assert_eq!(parse_element_token("s01a2b3c4:12:e"), None);
        assert_eq!(parse_element_token("s01a2b3c4:12:eX"), None);
        assert_eq!(parse_element_token("s01a2b3c4:12:7"), None);
        assert_eq!(parse_token("s01a2b3c4:12:e7"), None);
    }

    #[test]
    fn token_click_offsets_are_window_local_and_bounded() {
        let token = "s0badc0de:3";
        let mut bridge = Bridge::new(None);
        let (tag, id) = parse_token(token).expect("test token");
        let mut windows = BTreeMap::new();
        windows.insert(
            id,
            WindowInfo {
                id,
                title: String::new(),
                app_id: String::new(),
                output: String::new(),
                tag: None,
                rect: Some(Rect {
                    x: 2577,
                    y: 17,
                    width: 1254,
                    height: 1406,
                }),
                pid: None,
                minimized: false,
                floating: false,
                elements: Vec::new(),
                elements_truncated: false,
                a11y_code: None,
            },
        );
        bridge.current = Some(Snapshot {
            tag,
            focused: id,
            windows,
        });

        // Token-only clicks still land on the placed centre.
        let (view_id, cx, cy) = bridge.token_center(token).expect("centre");
        assert_eq!(view_id, 3);
        assert_eq!((cx, cy), (3204.0, 720.0));

        // Token + x/y is window-local: the reported click is rect + offset.
        let (view_id, x, y) = bridge
            .token_local_point(token, 675.0, 1366.0)
            .expect("window-local click");
        assert_eq!(view_id, 3);
        assert_eq!((x, y), (3252.0, 1383.0));

        // The top-left and the last interior coordinate are in bounds.
        assert_eq!(
            bridge.token_local_point(token, 0.0, 0.0).expect("top-left"),
            (3, 2577.0, 17.0)
        );
        assert_eq!(
            bridge
                .token_local_point(token, 1253.0, 1405.0)
                .expect("bottom-right interior"),
            (3, 3830.0, 1422.0)
        );

        // Out-of-bounds offsets are refused rather than silently centred.
        for (x, y) in [
            (-1.0, 0.0),
            (0.0, -1.0),
            (1254.0, 0.0),
            (0.0, 1406.0),
            (675.0, 1406.0),
        ] {
            let error = bridge
                .token_local_point(token, x, y)
                .expect_err("out of bounds");
            assert_eq!(error.code, "invalid_argument");
            assert!(
                error.message.contains("outside window 3"),
                "{}",
                error.message
            );
        }
        for (x, y) in [(f64::NAN, 0.0), (0.0, f64::INFINITY)] {
            let error = bridge
                .token_local_point(token, x, y)
                .expect_err("non-finite");
            assert_eq!(error.code, "invalid_argument");
        }
    }

    #[test]
    fn ax_click_picks_an_activation_action_not_clipboard_editing() {
        // A GTK button exposes exactly Click.
        assert_eq!(choose_activation_action(&["Click".into()]), Some(0));
        // A GTK window's default.activate beats toggle-maximized and close.
        assert_eq!(
            choose_activation_action(&[
                "window.close".into(),
                "window.toggle-maximized".into(),
                "default.activate".into()
            ]),
            Some(2)
        );
        // An entry exposes Activate.
        assert_eq!(choose_activation_action(&["Activate".into()]), Some(0));
        // A label's editing actions are not a click.
        assert_eq!(
            choose_activation_action(&[
                "clipboard.copy".into(),
                "selection.delete".into(),
                "menu.popup".into()
            ]),
            None
        );
        assert_eq!(choose_activation_action(&[]), None);
    }

    #[test]
    fn set_value_accepts_strings_and_numbers() {
        assert_eq!(
            set_value_parts(&json!("occluded-value")).expect("string"),
            ("occluded-value".to_owned(), None)
        );
        assert_eq!(
            set_value_parts(&json!("42")).expect("numeric string"),
            ("42".to_owned(), Some(42.0))
        );
        assert_eq!(
            set_value_parts(&json!(42)).expect("number"),
            ("42".to_owned(), Some(42.0))
        );
        assert_eq!(
            set_value_parts(&json!(true))
                .expect_err("bool refused")
                .code,
            "invalid_argument"
        );
    }

    #[test]
    fn typing_maps_shifted_and_named_characters() {
        // Plain 'a' is one tap: down, up.
        let plain = type_messages("a").expect("a");
        assert_eq!(plain.len(), 2);
        assert_eq!(
            plain[0],
            json!({"type": "osk.key", "keysym": 97, "pressed": true})
        );
        // '!' is Shift down, '1' tap, Shift up = 4 messages.
        let shifted = type_messages("!").expect("!");
        assert_eq!(shifted.len(), 4);
        assert_eq!(shifted[0]["keysym"], SHIFT_KEYSYM);
        assert_eq!(shifted[1]["keysym"], '1' as u32);
        // Newline is Return; a control character is refused.
        assert_eq!(
            type_messages("\n").expect("newline")[0]["keysym"],
            RETURN_KEYSYM
        );
        let refused = type_messages("\u{0007}").expect_err("control refused");
        assert_eq!(refused.code, "invalid_argument");
    }

    #[test]
    fn screenshot_selection_parses_output_window_and_scale() {
        let args = json!({"output": " DP-1 ", "scale": 0.5})
            .as_object()
            .expect("args object")
            .clone();
        assert_eq!(
            screenshot_output(&args).expect("output").as_deref(),
            Some("DP-1")
        );
        assert_eq!(screenshot_scale(&args).expect("scale"), Some(0.5));
        assert_eq!(screenshot_window_selector(&args).expect("window"), None);

        // `screen` is an alias, and disagreeing aliases are refused.
        let alias = json!({"screen": "HDMI-A-1"})
            .as_object()
            .expect("alias")
            .clone();
        assert_eq!(
            screenshot_output(&alias).expect("screen").as_deref(),
            Some("HDMI-A-1")
        );
        let both = json!({"output": "DP-1", "screen": "DP-2"})
            .as_object()
            .expect("both")
            .clone();
        assert_eq!(
            screenshot_output(&both).expect_err("conflict").code,
            "invalid_argument"
        );
        for bad in [json!(""), json!("   "), json!("-o")] {
            let bad_args = json!({"output": bad})
                .as_object()
                .expect("bad output")
                .clone();
            assert_eq!(
                screenshot_output(&bad_args).expect_err("bad output").code,
                "invalid_argument"
            );
        }

        // Scale is strictly (0.0, 1.0], and 1.0 stays the unscaled capture.
        for good in [json!(1), json!(1.0), json!(0.25), json!(0.999)] {
            let good_args = json!({"scale": good})
                .as_object()
                .expect("good scale")
                .clone();
            assert!(screenshot_scale(&good_args).expect("scale").is_some());
        }
        for bad in [
            json!(0),
            json!(0.0),
            json!(-0.5),
            json!(1.0001),
            json!("0.5"),
            json!(true),
        ] {
            let bad_args = json!({"scale": bad})
                .as_object()
                .expect("bad scale")
                .clone();
            assert_eq!(
                screenshot_scale(&bad_args).expect_err("bad scale").code,
                "invalid_argument",
                "scale {bad} must be refused"
            );
        }

        // Window selection accepts a token, an integer id, or the token alias.
        let token = json!({"window": "s01a2b3c4:12"})
            .as_object()
            .expect("token")
            .clone();
        assert_eq!(
            screenshot_window_selector(&token).expect("token selector"),
            Some(WindowSelector::Token("s01a2b3c4:12".into()))
        );
        let id = json!({"window": 12}).as_object().expect("id").clone();
        assert_eq!(
            screenshot_window_selector(&id).expect("id selector"),
            Some(WindowSelector::Id(12))
        );
        let alias = json!({"token": "s01a2b3c4:12"})
            .as_object()
            .expect("alias")
            .clone();
        assert_eq!(
            screenshot_window_selector(&alias).expect("alias selector"),
            Some(WindowSelector::Token("s01a2b3c4:12".into()))
        );
        let id_alias = json!({"window_id": 12})
            .as_object()
            .expect("id alias")
            .clone();
        assert_eq!(
            screenshot_window_selector(&id_alias).expect("id alias selector"),
            Some(WindowSelector::Id(12))
        );
        let id_both = json!({"window": 12, "window_id": 12})
            .as_object()
            .expect("duplicate id")
            .clone();
        assert_eq!(
            screenshot_window_selector(&id_both).expect("duplicate id selector"),
            Some(WindowSelector::Id(12))
        );
        let conflict = json!({"window": 12, "token": "s01a2b3c4:13"})
            .as_object()
            .expect("conflict")
            .clone();
        assert_eq!(
            screenshot_window_selector(&conflict)
                .expect_err("window/token conflict")
                .code,
            "invalid_argument"
        );
        let bad_window = json!({"window": -1})
            .as_object()
            .expect("negative id")
            .clone();
        assert_eq!(
            screenshot_window_selector(&bad_window)
                .expect_err("negative id")
                .code,
            "invalid_argument"
        );
    }

    #[test]
    fn chords_press_modifiers_in_canonical_order() {
        let (canonical, messages) = chord_messages("shift+ctrl+t").expect("chord");
        assert_eq!(canonical, "ctrl+shift+t");
        // ctrl down, shift down, t tap, shift up, ctrl up = 6 messages.
        assert_eq!(messages.len(), 6);
        assert_eq!(messages[0]["keysym"], CTRL_KEYSYM);
        assert_eq!(messages[1]["keysym"], SHIFT_KEYSYM);
        assert_eq!(messages[2]["keysym"], 't' as u32);
        assert_eq!(messages[3]["keysym"], 't' as u32);
        assert_eq!(messages[4]["keysym"], SHIFT_KEYSYM);
        assert_eq!(messages[5]["keysym"], CTRL_KEYSYM);
        // A shifted character in a chord joins Shift rather than doubling it.
        let (canonical, messages) = chord_messages("ctrl+?").expect("chord");
        assert_eq!(canonical, "ctrl+shift+?");
        assert_eq!(messages.len(), 6);
        // Unknown names are refused.
        assert!(chord_messages("ctrl+nope").is_err());
        assert!(chord_messages("hyper+a").is_err());
    }

    #[test]
    fn compact_json_is_the_default_and_pretty_is_opt_in() {
        let value = json!({"ok": true, "windows": [{"id": 1}]});
        let compact = serialize_json(&value, false);
        assert_eq!(compact, r#"{"ok":true,"windows":[{"id":1}]}"#);
        assert!(!compact.contains('\n'));
        let indented = serialize_json(&value, true);
        assert!(indented.contains('\n'));
        assert!(indented.contains("  \"ok\""));
    }

    #[test]
    fn capture_options_parse_bounds_and_window_filter() {
        let empty = Map::new();
        let defaults = parse_capture_options(&empty).expect("defaults");
        assert!(defaults.bounds.enabled);
        assert_eq!(defaults.bounds.max_elements, MAX_A11Y_ELEMENTS);
        assert_eq!(defaults.bounds.max_depth, MAX_A11Y_DEPTH);
        assert_eq!(defaults.bounds.max_text, MAX_A11Y_TEXT);
        assert!(defaults.window.is_none());

        let args = json!({
            "elements": false,
            "window": "  Subject-A ",
            "max_elements": 7,
            "max_text": 11,
            "depth": 2
        })
        .as_object()
        .cloned()
        .unwrap();
        let options = parse_capture_options(&args).expect("bounded");
        assert!(!options.bounds.enabled);
        assert_eq!(options.bounds.max_elements, 7);
        assert_eq!(options.bounds.max_text, 11);
        assert_eq!(options.bounds.max_depth, 2);
        assert!(matches!(
            &options.window,
            Some(WindowFilter::Text(text)) if text == "subject-a"
        ));

        let token = json!({"window": "s01a2b3c4:42"})
            .as_object()
            .cloned()
            .unwrap();
        assert!(matches!(
            parse_capture_options(&token).expect("token").window,
            Some(WindowFilter::Id(42))
        ));
        let id = json!({"window": 42}).as_object().cloned().unwrap();
        assert!(matches!(
            parse_capture_options(&id).expect("id").window,
            Some(WindowFilter::Id(42))
        ));

        let too_many = json!({"max_elements": MAX_A11Y_ELEMENTS_LIMIT + 1})
            .as_object()
            .cloned()
            .unwrap();
        assert_eq!(
            parse_capture_options(&too_many)
                .expect_err("over ceiling")
                .code,
            "invalid_argument"
        );
        let negative = json!({"depth": -1}).as_object().cloned().unwrap();
        assert_eq!(
            parse_capture_options(&negative).expect_err("negative").code,
            "invalid_argument"
        );
    }

    #[test]
    fn capture_after_accepts_modes_and_boolean_compat() {
        let mode = |value: Value| {
            let mut args = Map::new();
            args.insert("capture_after".into(), value);
            parse_capture_after(&args).expect("valid capture_after")
        };
        assert_eq!(parse_capture_after(&Map::new()).unwrap(), CaptureAfter::Off);
        assert_eq!(mode(json!(true)), CaptureAfter::Diff);
        assert_eq!(mode(json!(false)), CaptureAfter::Off);
        assert_eq!(mode(json!("summary")), CaptureAfter::Summary);
        assert_eq!(mode(json!("diff")), CaptureAfter::Diff);
        assert_eq!(mode(json!("full")), CaptureAfter::Full);
        let mut bad = Map::new();
        bad.insert("capture_after".into(), json!("everything"));
        assert_eq!(
            parse_capture_after(&bad).expect_err("bad mode").code,
            "invalid_argument"
        );
        let mut bad_type = Map::new();
        bad_type.insert("capture_after".into(), json!(7));
        assert_eq!(
            parse_capture_after(&bad_type).expect_err("bad type").code,
            "invalid_argument"
        );
    }

    #[test]
    fn window_json_reports_truncation_and_summary_omits_elements() {
        let window = WindowInfo {
            id: 7,
            title: "Demo".into(),
            app_id: "demo".into(),
            output: "DP-1".into(),
            tag: None,
            rect: Some(Rect {
                x: 1,
                y: 2,
                width: 3,
                height: 4,
            }),
            pid: Some(99),
            minimized: false,
            floating: false,
            elements: Vec::new(),
            elements_truncated: true,
            a11y_code: None,
        };
        let full = window.to_json(0x01a2_b3c4, 7);
        assert_eq!(full["token"], "s01a2b3c4:7");
        assert_eq!(full["focused"], true);
        assert_eq!(full["elements_count"], 0);
        assert_eq!(full["elements_truncated"], true);
        assert_eq!(full["elements"], json!([]));

        let summary = window.to_summary_json(0x01a2_b3c4, 0);
        assert_eq!(summary["token"], "s01a2b3c4:7");
        assert!(summary.get("elements").is_none());
        assert!(summary.get("elements_truncated").is_none());

        let omitted = window.to_omitted_elements_json(0x01a2_b3c4, 0);
        assert_eq!(omitted["elements"], json!([]));
        assert_eq!(omitted["elements_omitted"], true);
    }

    fn window_info(id: u32, rect: Rect, floating: bool, minimized: bool) -> WindowInfo {
        WindowInfo {
            id,
            title: format!("window-{id}"),
            app_id: format!("app-{id}"),
            output: "DP-1".into(),
            tag: None,
            rect: Some(rect),
            pid: Some(100 + id as i64),
            minimized,
            floating,
            elements: Vec::new(),
            elements_truncated: false,
            a11y_code: None,
        }
    }

    #[test]
    fn selector_validation_rejects_conflicts_and_keeps_click_token_offsets() {
        let check = |action: &str, value: Value| {
            let object = value.as_object().expect("object");
            validate_action_arguments(action, object)
        };

        // Valid selector combinations, including the click token+x/y offset.
        for (action, value) in [
            ("click", json!({"token": "s01a2b3c4:3", "x": 10, "y": 20})),
            ("click", json!({"token": "s01a2b3c4:3"})),
            ("click", json!({"x": 10, "y": 20})),
            ("click", json!({"element": "s01a2b3c4:3:e0"})),
            ("click", json!({"element": 0, "token": "s01a2b3c4:3"})),
            ("scroll", json!({"token": "s01a2b3c4:3", "dx": 1})),
            ("scroll", json!({"x": 10, "y": 20, "dy": -1})),
            ("type", json!({"element": "s01a2b3c4:3:e0", "text": "hi"})),
            ("type", json!({"token": "s01a2b3c4:3", "text": "hi"})),
            ("key", json!({"token": "s01a2b3c4:3", "key": "Return"})),
            (
                "set_value",
                json!({"element": 0, "token": "s01a2b3c4:3", "value": "hi"}),
            ),
            ("move", json!({"x": 10, "y": 20})),
            (
                "wait_for",
                json!({"events": ["view.focused"], "timeout_ms": 60000}),
            ),
        ] {
            check(action, value).unwrap_or_else(|error| {
                panic!("expected `{action}` to accept selector: {}", error.message)
            });
        }

        // Conflicting/unsupported selectors are invalid_argument, never ignored.
        for (action, value) in [
            (
                "scroll",
                json!({"token": "s01a2b3c4:3", "x": 10, "y": 20, "dx": 1}),
            ),
            ("scroll", json!({"token": "s01a2b3c4:3", "x": 10, "dx": 1})),
            ("move", json!({"token": "s01a2b3c4:3", "x": 10, "y": 20})),
            (
                "click",
                json!({"element": "s01a2b3c4:3:e0", "token": "s01a2b3c4:3"}),
            ),
            ("key", json!({"element": "s01a2b3c4:3:e0", "key": "Return"})),
            (
                "scroll",
                json!({"element": 0, "token": "s01a2b3c4:3", "dx": 1}),
            ),
            (
                "move",
                json!({"element": 0, "token": "s01a2b3c4:3", "x": 10, "y": 20}),
            ),
            (
                "click",
                json!({"element": 0, "token": "s01a2b3c4:3", "x": 10, "y": 20}),
            ),
            (
                "click",
                json!({"element": 0, "token": "s01a2b3c4:3", "button": "left"}),
            ),
            (
                "type",
                json!({"element": 0, "token": "s01a2b3c4:3", "text": "hi", "x": 1}),
            ),
            (
                "set_value",
                json!({"element": 0, "token": "s01a2b3c4:3", "value": "hi", "button": "left"}),
            ),
            (
                "type",
                json!({"token": "s01a2b3c4:3", "text": "hi", "y": 5}),
            ),
            (
                "wait_for",
                json!({"events": ["view.focused"], "timeout_ms": 60001}),
            ),
        ] {
            let error = check(action, value).expect_err("selector must be rejected");
            assert_eq!(
                error.code, "invalid_argument",
                "{action}: {}",
                error.message
            );
        }
    }

    #[test]
    fn pixel_click_view_at_prefers_topmost_containing_window() {
        let token = "s0badc0de:1";
        let (tag, _) = parse_token(token).expect("test token");
        let mut windows = BTreeMap::new();
        for (id, rect, floating, minimized) in [
            (
                1,
                Rect {
                    x: 0,
                    y: 0,
                    width: 100,
                    height: 100,
                },
                false,
                false,
            ),
            (
                2,
                Rect {
                    x: 50,
                    y: 50,
                    width: 100,
                    height: 100,
                },
                false,
                false,
            ),
            (
                3,
                Rect {
                    x: 60,
                    y: 60,
                    width: 20,
                    height: 20,
                },
                true,
                false,
            ),
            (
                4,
                Rect {
                    x: 0,
                    y: 0,
                    width: 200,
                    height: 200,
                },
                true,
                true,
            ),
        ] {
            windows.insert(id, window_info(id, rect, floating, minimized));
        }
        let mut bridge = Bridge::new(None);
        bridge.current = Some(Snapshot {
            tag,
            focused: 0,
            windows,
        });

        // Overlap 1/2: higher id wins when neither is floating over the other.
        assert_eq!(bridge.view_at(55.0, 55.0), Some(2));
        // Floating window 3 beats tiled windows 1 and 2 inside its rect.
        assert_eq!(bridge.view_at(70.0, 70.0), Some(3));
        // Minimized floating window 4 is skipped.
        assert_eq!(bridge.view_at(5.0, 5.0), Some(1));
        // Within one band the focused window wins over a higher-id sibling.
        if let Some(snapshot) = bridge.current.as_mut() {
            snapshot.focused = 1;
        }
        assert_eq!(bridge.view_at(55.0, 55.0), Some(1));
        // Outside every window resolves no target.
        assert_eq!(bridge.view_at(500.0, 500.0), None);
    }

    #[test]
    fn missing_elements_preserve_a11y_degradation_codes() {
        let token = "s0badc0de:3";
        let (tag, id) = parse_token(token).expect("test token");
        for code in ["a11y_unavailable", "a11y_no_app", "a11y_no_pid"] {
            let mut windows = BTreeMap::new();
            let mut window = window_info(
                id,
                Rect {
                    x: 0,
                    y: 0,
                    width: 100,
                    height: 100,
                },
                false,
                false,
            );
            window.elements.clear();
            window.a11y_code = Some(code);
            windows.insert(id, window);
            let mut bridge = Bridge::new(None);
            bridge.current = Some(Snapshot {
                tag,
                focused: id,
                windows,
            });

            for args in [
                json!({"element": 0, "token": token}),
                json!({"element": format!("s{tag:08x}:{id}:e0")}),
            ] {
                let error = bridge
                    .resolve_element(args.as_object().expect("object"))
                    .expect_err("empty element list")
                    .code;
                assert_eq!(error, code);
            }
        }
    }

    #[test]
    fn focus_verdict_separates_already_focused_from_action_effect() {
        let changed = verdict_from_focus(Some(2), Some(1), Some(&json!({"focused": 2})));
        let focus = changed.0.expect("focus object");
        assert_eq!(focus["verdict"], "changed");
        assert_eq!(focus["changed"], true);
        assert_eq!(focus["before"], 1);
        assert_eq!(focus["after"], 2);
        assert_eq!(changed.1, "confirmed");

        let already = verdict_from_focus(Some(2), Some(2), Some(&json!({"focused": 2})));
        let focus = already.0.expect("focus object");
        assert_eq!(focus["verdict"], "already_focused");
        assert_eq!(focus["changed"], false);
        assert_eq!(
            already.1, "unverifiable",
            "an already-focused no-op must not confirm the action"
        );

        let noop = verdict_from_focus(Some(2), Some(1), Some(&json!({"focused": 1})));
        assert_eq!(noop.0.expect("focus object")["verdict"], "suspected_noop");
        assert_eq!(noop.1, "suspected_noop");

        let lost = verdict_from_focus(Some(2), Some(2), Some(&json!({"focused": 1})));
        assert_eq!(lost.0.expect("focus object")["verdict"], "focus_lost");
        assert_eq!(lost.1, "unverifiable");

        let unobserved = verdict_from_focus(Some(2), Some(1), None);
        assert_eq!(
            unobserved.0.expect("focus object")["verdict"],
            "unverifiable"
        );
        assert_eq!(unobserved.1, "unverifiable");

        let untargeted = verdict_from_focus(None, Some(1), Some(&json!({"focused": 1})));
        assert!(untargeted.0.is_none());
        assert_eq!(untargeted.1, "unverifiable");
    }

    #[test]
    fn wait_for_prefers_newest_backlog_match_and_refuses_clamped_timeout() {
        let mut bridge = Bridge::new(None);
        bridge.push_backlog(json!({"type": "view.focused", "id": 1}));
        bridge.push_backlog(json!({"type": "view.focused", "id": 2}));
        let args = json!({"events": ["view.focused"], "timeout_ms": 25})
            .as_object()
            .cloned()
            .unwrap();
        let newest = bridge.wait_for(&args).expect("newest backlog match");
        assert_eq!(newest["matched"], true);
        assert_eq!(newest["from_backlog"], true);
        assert_eq!(newest["event"]["id"], 2);
        let older = bridge.wait_for(&args).expect("older backlog match");
        assert_eq!(older["from_backlog"], true);
        assert_eq!(older["event"]["id"], 1);

        let clamped = json!({"events": ["view.focused"], "timeout_ms": 60_001})
            .as_object()
            .cloned()
            .unwrap();
        let error = bridge.wait_for(&clamped).expect_err("over ceiling");
        assert_eq!(error.code, "invalid_argument");
        assert!(error.message.contains("60000"), "{}", error.message);
    }
}
