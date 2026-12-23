// SPDX-License-Identifier: MIT
//
// Inbound messages: shell to compositor. Ports the dispatch table at
// src/ipc.c:1415 and the handlers above it.
//
// Field-level fidelity matters more than it looks. Several handlers distinguish
// "absent" from "present and false" — `view.visible` defaults to true when the
// key is missing, `output.hdr` *toggles* when `enabled` is absent rather than
// disabling — so the defaults encoded here are part of the protocol, not
// convenience.

use serde::{Deserialize, Serialize};

use crate::event::GestureKind;
use crate::geometry::{Box, PartialBox, Transform};

/// One kind and finger count the shell wants as a live sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GestureCaptureSpec {
    pub kind: GestureKind,
    pub fingers: u32,
}

/// A string that must never reach the log.
///
/// `Request` derives `Debug` and two lines in `apply` print a whole request
/// when they refuse one — `tracing::warn!("refusing {request:?} ...")` — so a
/// password carried in a plain `String` field would be written to the
/// compositor's log by the very code that exists to be careful about a locked
/// session. The wrapper makes that impossible rather than making it a rule
/// somebody has to remember: the only `Debug` this has prints a fixed
/// placeholder, and reading the value takes naming the field.
///
/// Serialisation is transparent, because the wire format is a JSON string and
/// the page knows nothing about this type. A clone owns a separate `String`,
/// and both it and the original run the same wipe before deallocation.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Secret(pub String);

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<secret>")
    }
}

impl Secret {
    /// The value itself, for the one caller that has to hand it to PAM.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        // SAFETY: NUL is valid UTF-8, so overwriting initialized bytes cannot
        // violate `String`'s invariant. Every pointer comes from the live,
        // exclusively borrowed buffer; volatile writes survive optimization.
        unsafe {
            for byte in self.0.as_mut_vec() {
                std::ptr::write_volatile(byte, 0);
            }
        }
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    }
}

#[cfg(test)]
mod secret_drop_tests {
    use super::*;
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};

    const PROBE_LEN: usize = 7;
    static WATCHED_PTR: AtomicUsize = AtomicUsize::new(0);
    static OBSERVED_READY: AtomicBool = AtomicBool::new(false);
    static OBSERVED_BYTES: [AtomicU8; PROBE_LEN] = [
        AtomicU8::new(0),
        AtomicU8::new(0),
        AtomicU8::new(0),
        AtomicU8::new(0),
        AtomicU8::new(0),
        AtomicU8::new(0),
        AtomicU8::new(0),
    ];

    /// Observe the bytes at the allocator boundary, before `System::dealloc`
    /// invalidates the pointer. Reading a freed heap allocation in the test
    /// would make the repro itself undefined behaviour.
    struct DropObserver;

    unsafe impl GlobalAlloc for DropObserver {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            // SAFETY: the caller upholds `GlobalAlloc::alloc`'s layout contract.
            unsafe { System.alloc(layout) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            if WATCHED_PTR.load(Ordering::Relaxed) == ptr as usize && layout.size() >= PROBE_LEN {
                for (index, observed) in OBSERVED_BYTES.iter().enumerate() {
                    // SAFETY: the watched allocation is at least PROBE_LEN bytes,
                    // and `System::dealloc` has not invalidated it yet.
                    observed.store(unsafe { ptr.add(index).read() }, Ordering::Relaxed);
                }
                WATCHED_PTR.store(0, Ordering::Relaxed);
                OBSERVED_READY.store(true, Ordering::Release);
            }
            // SAFETY: `ptr` and `layout` are the pair passed to this allocator.
            unsafe { System.dealloc(ptr, layout) }
        }
    }

    #[global_allocator]
    static ALLOCATOR: DropObserver = DropObserver;

    fn bytes_at_deallocation(ptr: *const u8, drop_value: impl FnOnce()) -> [u8; PROBE_LEN] {
        for observed in &OBSERVED_BYTES {
            observed.store(0, Ordering::Relaxed);
        }
        OBSERVED_READY.store(false, Ordering::Relaxed);
        WATCHED_PTR.store(ptr as usize, Ordering::Relaxed);
        drop_value();
        assert!(
            OBSERVED_READY.load(Ordering::Acquire),
            "the watched Secret allocation was not deallocated"
        );
        std::array::from_fn(|index| OBSERVED_BYTES[index].load(Ordering::Relaxed))
    }

    #[test]
    fn secret_buffers_are_wiped_on_normal_clone_and_panic_drops() {
        let secret = Secret("hunter2".to_owned());
        let ptr = secret.0.as_ptr();
        assert_eq!(
            bytes_at_deallocation(ptr, || drop(secret)),
            [0; PROBE_LEN],
            "a normal drop must wipe the String before freeing it"
        );

        let original = Secret("hunter2".to_owned());
        let cloned = original.clone();
        assert_ne!(original.0.as_ptr(), cloned.0.as_ptr());
        let ptr = cloned.0.as_ptr();
        assert_eq!(
            bytes_at_deallocation(ptr, || drop(cloned)),
            [0; PROBE_LEN],
            "every clone owns a buffer that needs the same wipe"
        );

        let secret = Secret("hunter2".to_owned());
        let ptr = secret.0.as_ptr();
        let observed = bytes_at_deallocation(ptr, || {
            let outcome = std::panic::catch_unwind(move || {
                assert_eq!(format!("{secret:?}"), "<secret>");
                panic!("intentional Secret drop-unwind probe");
            });
            assert!(outcome.is_err());
        });
        assert_eq!(
            observed, [0; PROBE_LEN],
            "drop glue must wipe the String during panic unwinding too"
        );
    }

    #[test]
    fn secret_wire_format_and_debug_output_are_unchanged() {
        let secret: Secret = serde_json::from_str(r#""hunter2""#).expect("JSON string");
        assert_eq!(secret.expose(), "hunter2");
        assert_eq!(
            serde_json::to_string(&secret).expect("serialize Secret"),
            r#""hunter2""#
        );
        assert_eq!(format!("{secret:?}"), "<secret>");
    }
}

/// One request as the log may see it.
///
/// `Request` is printed whole when `apply` refuses one against a locked
/// session, and at debug for every message the compositor receives. Four of
/// its fields must not reach that log: `session.unlock`'s password already
/// travels in [`Secret`], and `network.connect`'s passphrase is a plain
/// `Option<String>` because that is the wire shape and the handler wants a
/// `String`. The derived `Debug` printed that passphrase. This implementation
/// serialises the request and replaces every value under a known secret key,
/// at any depth, with a fixed placeholder, so a future secret named
/// `password` or `passphrase` is covered without anybody having to remember
/// a logging rule.
///
/// `session.save`'s `state` and `shell.exec`'s `command` are redacted by
/// variant rather than by key. The saved session is the serialized twin of
/// the `session.restore` event `Event` keeps off the broadcast channel, and
/// the `shell.exec` command is an arbitrary host command line (`curl`, paths,
/// inline tokens), not the fixed verb `shell.command` carries — so both
/// blanks the whole field under its variant even though `state` and
/// `command` are also field names on public messages.
impl std::fmt::Debug for Request {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match serde_json::to_value(self) {
            Ok(mut value) => {
                let mut secret: &[&str] = &["password", "passphrase"];
                // The saved session and a host command line are whole-field
                // payloads, redacted by variant like `Event::SessionRestore`:
                // keying on `state`/`command` would also blank the public
                // `shell.command` verb and nested config values.
                if matches!(self, Self::SessionSave { .. }) {
                    secret = &["state", "password", "passphrase"];
                } else if matches!(self, Self::ShellExec { .. }) {
                    secret = &["command", "password", "passphrase"];
                }
                redact_secrets(&mut value, secret);
                write!(f, "{value}")
            }
            // A float JSON cannot carry (a NaN layout scale) is the one way
            // this can fail. Nothing sensitive is printed either way.
            Err(_) => f.write_str("<request>"),
        }
    }
}

/// Replace the value under every key in `secret` with `<secret>`, at any
/// depth.
///
/// Both `Debug` implementations in this crate print through it: `Request` for
/// the password on `session.unlock`, the passphrase on `network.connect`, and
/// — by variant, like `Event` below — the saved session on `session.save` and
/// the host command line on `shell.exec`, and `Event` for the payloads its
/// `is_private` keeps off the broadcast channel (clipboard text, notification
/// bodies, the saved session, an AI login's device code and failure text, and
/// an AI account's usage and reset times). Walking the *serialised* message
/// rather than the struct is what covers a secret nested inside a list —
/// `clipboard.history`'s entries, `ai.usage`'s rows — with the same rule as a
/// field on the variant.
pub(crate) fn redact_secrets(value: &mut serde_json::Value, secret: &[&str]) {
    match value {
        serde_json::Value::Object(fields) => {
            for (name, field) in fields.iter_mut() {
                if secret.contains(&name.as_str()) {
                    *field = serde_json::Value::String("<secret>".to_owned());
                } else {
                    redact_secrets(field, secret);
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                redact_secrets(item, secret);
            }
        }
        _ => {}
    }
}

/// A message from the shell to the compositor.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum Request {
    /// Place a window. The shell measured a hole in its own DOM and is telling
    /// the compositor where it landed.
    #[serde(rename = "view.layout")]
    ViewLayout(ViewLayout),

    #[serde(rename = "view.visible")]
    ViewVisible {
        #[serde(deserialize_with = "view_id")]
        id: u32,
        /// Absent means visible (`src/ipc.c:919`).
        #[serde(default = "yes")]
        visible: bool,
    },

    #[serde(rename = "view.fullscreen")]
    ViewFullscreen {
        #[serde(deserialize_with = "view_id")]
        id: u32,
        /// Absent means not fullscreen (`src/ipc.c:1182`).
        #[serde(default)]
        fullscreen: bool,
    },

    #[serde(rename = "view.maximized")]
    ViewMaximized {
        #[serde(deserialize_with = "view_id")]
        id: u32,
        /// Absent means not maximized.
        #[serde(default)]
        maximized: bool,
    },

    #[serde(rename = "view.minimized")]
    ViewMinimized {
        #[serde(deserialize_with = "view_id")]
        id: u32,
        /// Absent means restored.
        #[serde(default)]
        minimized: bool,
    },

    #[serde(rename = "view.focus")]
    ViewFocus {
        #[serde(deserialize_with = "view_id")]
        id: u32,
    },

    #[serde(rename = "view.close")]
    ViewClose {
        #[serde(deserialize_with = "view_id")]
        id: u32,
    },

    /// Per-window opacity, driven a frame at a time by a tween in the shell.
    /// The shell cannot fade a window with CSS: the frame is DOM, the contents
    /// are a surface the compositor draws.
    #[serde(rename = "view.opacity")]
    ViewOpacity {
        #[serde(deserialize_with = "view_id")]
        id: u32,
        /// Absent means opaque; the value is clamped to `0.0..=1.0`
        /// (`src/ipc.c:897`).
        #[serde(default = "one")]
        opacity: f64,
    },

    /// Stable per-window opacity multiplier resolved from window rules. Kept
    /// separate from `view.opacity`, which the shell continuously rewrites
    /// while animating and arranging windows.
    #[serde(rename = "view.opacity_rule")]
    ViewOpacityRule {
        #[serde(deserialize_with = "view_id")]
        id: u32,
        #[serde(default = "one")]
        opacity: f64,
    },

    /// Allow or deny capture of one window. Both fields are required: capture
    /// policy must be explicit rather than inferred from a malformed rule.
    #[serde(rename = "view.capture")]
    ViewCapture {
        #[serde(deserialize_with = "view_id")]
        id: u32,
        capture: bool,
    },

    /// The current first-matching rule asks for tearing on this window,
    /// Hyprland's `tearing` effect. Required, so a malformed rule cannot
    /// silently grant it.
    #[serde(rename = "view.tearing")]
    ViewTearing {
        #[serde(deserialize_with = "view_id")]
        id: u32,
        tearing: bool,
    },

    /// The current first-matching rule asks for blur behind this window,
    /// Hyprland's `blur` effect: the same framebuffer effect a client gets
    /// from `ext-background-effect-v1`, forced onto a surface that never
    /// asked for it. Required, so a malformed rule cannot silently grant it.
    #[serde(rename = "view.blur")]
    ViewBlur {
        #[serde(deserialize_with = "view_id")]
        id: u32,
        blur: bool,
    },

    /// The current first-matching rule keeps the session awake, Hyprland's
    /// `idle_inhibit` effect. Required for the same reason.
    #[serde(rename = "view.idle_inhibit")]
    ViewIdleInhibit {
        #[serde(deserialize_with = "view_id")]
        id: u32,
        inhibit: bool,
    },

    /// The current first-matching rule confines the pointer to this window
    /// while it is focused, Hyprland's `confine_pointer` effect — the cursor
    /// stays on a game's monitor without the client asking for a constraint.
    /// Required, so a malformed rule cannot silently grant it.
    #[serde(rename = "view.confine_pointer")]
    ViewConfinePointer {
        #[serde(deserialize_with = "view_id")]
        id: u32,
        confine: bool,
    },

    /// The shell's answer to a not-responding dialog: `"quit"` forces the
    /// window's client closed, `"wait"` leaves it be. Either clears the flag.
    #[serde(rename = "view.anr_resolve")]
    ViewAnrResolve {
        #[serde(deserialize_with = "view_id")]
        id: u32,
        action: String,
    },

    /// Whether the window is drawn with server decorations, Hyprland's
    /// `decorate` effect. Optional, unlike its neighbours: absent is the
    /// global policy, and `null` takes a rule back off — a rule that stopped
    /// matching has to be able to hand the decision back.
    #[serde(rename = "view.decorations")]
    ViewDecorations {
        #[serde(deserialize_with = "view_id")]
        id: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        decorate: Option<bool>,
    },

    /// Ask for `config` and one `view.added` per mapped window, followed by a
    /// `viewport.snapshot.complete` terminator carrying `seq` and `focused`.
    ///
    /// With `since`, reply with only the windows added, removed or changed
    /// since the snapshot that `seq` named (plus the terminator); a `since`
    /// that is unknown, expired or from another trust scope falls back to a
    /// full snapshot whose terminator has `full: true`.
    #[serde(rename = "view.query")]
    ViewQuery {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        since: Option<u64>,
    },

    /// Give the keyboard to the wallpaper terminal on the active monitor, or
    /// take it back.
    ///
    /// The same toggle the `background` keybinding fires, and the only other
    /// way in. It is a request rather than a property of the client because
    /// the whole point of that client is that focus never reaches it by
    /// accident: it is not a view, so `view.focus` cannot name it, and this
    /// says "deliberately, now".
    #[serde(rename = "background.focus")]
    BackgroundFocus,

    /// Move keyboard focus to the shell itself.
    #[serde(rename = "shell.focus")]
    ShellFocus,

    /// Where the shell drew something that belongs above the windows, in the
    /// layout's own coordinates.
    ///
    /// The shell is one buffer under the whole desktop — the windows are
    /// painted into holes in it — so anything it draws is behind them unless
    /// it says where. A zero size means there is nothing on top any more.
    #[serde(rename = "screencast.rect")]
    ScreencastRect {
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    },

    /// Enter or leave the overview. While it is up the shell draws miniatures
    /// of every window and input is routed to the shell.
    #[serde(rename = "shell.overview")]
    ShellOverview {
        #[serde(default)]
        active: bool,
    },

    /// Store the shell's own serialisation verbatim.
    #[serde(rename = "session.save")]
    SessionSave { state: String },

    #[serde(rename = "session.query")]
    SessionQuery,

    /// Ask whether the session is locked right now.
    ///
    /// `session.lock`/`session.unlock` are broadcast edges, so a client that
    /// connects while the session is already locked has missed the edge and
    /// cannot tell a locked session from an unlocked one. This is the
    /// authoritative read: the compositor answers the asker alone with a
    /// `session.lock.state`, whether or not a lock event ever reached that
    /// connection.
    #[serde(rename = "session.lock.query")]
    SessionLockQuery,

    /// Lock the session now.
    ///
    /// The power menu's Lock row, and anything else that wants the one thing
    /// the `lock` binding and the idle deadline do. Deliberately *not* a
    /// `power.action` verb: the three verbs there all go out to logind, and
    /// locking is this compositor's own move — see `PowerAction`'s own note
    /// about quitting, which is the same argument.
    ///
    /// Not refused while the session is already locked, because it does
    /// nothing then: `lock_session` leaves a lock that is already drawing
    /// alone. It is refused nowhere else either — asking a machine to lock is
    /// the safe direction, and anything that can reach the control socket can
    /// already do worse than lock the screen.
    #[serde(rename = "session.lock")]
    SessionLock,

    /// The shell has painted the lock screen for this lock.
    ///
    /// The compositor draws nothing of the shell's buffer while the session is
    /// locked until this arrives *and* a further frame lands after it. See
    /// `ViewportState::lock_screen_is_drawing` for why both halves are needed
    /// and what the failure being guarded against looks like.
    #[serde(rename = "session.lock.drawn")]
    SessionLockDrawn { generation: u64 },

    /// Somebody typed a password at the lock screen.
    ///
    /// The compositor hands it to PAM on a thread of its own and answers with
    /// `session.unlock` or `session.lock.error`. The shell never learns
    /// whether a password was close; there is one answer and it is yes or no.
    ///
    /// `generation` is the lock the password was typed at. An attempt against
    /// a lock that has already ended is dropped rather than checked, which is
    /// what stops a keystroke queued behind a slow PAM stack from unlocking
    /// the *next* lock.
    #[serde(rename = "session.unlock")]
    SessionUnlock {
        generation: u64,
        /// Never logged. See [`Secret`].
        password: Secret,
    },

    #[serde(rename = "notification.action")]
    NotificationAction {
        id: u32,
        /// The key the application supplied, not the label the shell drew.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        action: Option<String>,
    },

    #[serde(rename = "notification.dismiss")]
    NotificationDismiss { id: u32 },

    #[serde(rename = "notification.expire")]
    NotificationExpire { id: u32 },

    /// Send the history back, as `notification.history`.
    ///
    /// Asked for when the centre opens. The compositor also sends it
    /// unprompted whenever it changes, so a centre already open stays right
    /// without asking again.
    #[serde(rename = "notification.list")]
    NotificationList,

    /// Drop one notification from the history, or all of them.
    ///
    /// `id` absent is "forget everything", which is the button at the bottom
    /// of the centre — the same shape as `clipboard.forget`, and for the same
    /// reason: one verb, because a list and a row are the same act at
    /// different scales. An explicit `"id": null` is refused rather than
    /// read as absent: null is not a missing field, and reading it as
    /// "forget everything" would make a malformed message destructive.
    ///
    /// Forgetting is not closing. A notification the sender still considers
    /// open is not reported closed by this: the sender was already told when
    /// the popup went, and being tidied out of a list the sender cannot see
    /// is not an event it has any use for.
    #[serde(rename = "notification.forget")]
    NotificationForget {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[serde(deserialize_with = "id_not_null")]
        id: Option<u32>,
    },

    /// A tray item was clicked, or scrolled over.
    ///
    /// The shell draws the tray, so the shell is what knows which item was
    /// hit and where on the screen it sits — an application opening its own
    /// menu is told the pointer's position and puts its window there, so the
    /// coordinates are part of the message rather than something the
    /// compositor guesses afterwards.
    #[serde(rename = "tray.activate")]
    TrayActivate {
        /// The `id` from `tray.update`. An item that has since gone is
        /// ignored rather than refused: a click landing as an application
        /// exits is a race, not a mistake the user can do anything about.
        id: String,
        /// `"primary"`, `"secondary"` or `"menu"`. Anything else is refused.
        /// An item that says `is_menu` gets its menu from a primary click too,
        /// which is what the property is for.
        #[serde(default)]
        button: String,
        /// Where the pointer was, in the layout's own coordinates — what the
        /// item is handed so it can place its own window.
        #[serde(default)]
        x: i32,
        #[serde(default)]
        y: i32,
    },

    /// The clipboard history, please — what a picker asks when it opens.
    #[serde(rename = "clipboard.query")]
    ClipboardQuery,

    /// Put an entry back on the clipboard.
    ///
    /// The compositor becomes the owner of the selection, which is the whole
    /// point of keeping the history: the application that copied it may have
    /// exited hours ago, and a Wayland selection lives only as long as the
    /// client offering it.
    #[serde(rename = "clipboard.paste")]
    ClipboardPaste { id: u32 },

    /// Forget one entry, or — with no id — all of them, which is what somebody
    /// asks for after copying a password. An explicit `"id": null` is refused
    /// rather than read as absent, for the same reason as `notification.forget`.
    #[serde(rename = "clipboard.forget")]
    ClipboardForget {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[serde(deserialize_with = "id_not_null")]
        id: Option<u32>,
    },

    /// The applications the launcher can start, please — what the picker asks
    /// when it opens, and again on every keystroke of its filter.
    ///
    /// The scan and the filtering are the compositor's: the shell is a web
    /// page and cannot read `XDG_DATA_DIRS`, and a filter the page applied to
    /// a list it had cached would be filtering a list that went stale the
    /// moment a package installed a new entry. The answer is a
    /// `launcher.list`, whole, with the icons already resolved.
    #[serde(rename = "launcher.query")]
    LauncherQuery {
        /// The text in the filter field, lowercased or not — the match is
        /// case-insensitive either way. Absent is the unfiltered list, which
        /// is what the picker sends when it opens.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        filter: Option<String>,
    },

    /// Start the application the picker's highlighted row names.
    ///
    /// An `id` from the last `launcher.list`, not a name: the list is
    /// re-scanned on every query, and a name would be a second spelling of
    /// the same thing the compositor already has. The launch carries an
    /// xdg-activation token minted for it, so the window that appears opens
    /// focused rather than behind whatever the user moved on to.
    ///
    /// `generation` is the list the row came from, echoed back from the
    /// `launcher.list` that drew it. The picker sends a query on every
    /// keystroke and does not wait for the answer before it lets the user
    /// press Enter, so a launch that names a generation the compositor has
    /// moved past is a row from a list that is no longer the one on screen,
    /// and it is refused rather than started.
    #[serde(rename = "launcher.launch")]
    LauncherLaunch { id: u32, generation: u64 },

    /// A button on the bar's media widget.
    ///
    /// Goes to whichever player the compositor last reported, which is the one
    /// the widget is drawing — naming it here would be a name the shell read
    /// off a message that may already have been replaced.
    #[serde(rename = "mpris.control")]
    MprisControl {
        /// `"play-pause"`, `"next"`, `"previous"` or `"stop"`. Anything else
        /// is refused: this is a string from a page, and the interface has
        /// methods a bar has no business calling.
        action: String,
    },

    /// Start an interactive OAuth login for an AI bar provider. Currently
    /// OpenAI only; unknown providers are refused by the compositor.
    #[serde(rename = "ai.login")]
    AiLogin { provider: String },

    /// Switch the power profile.
    ///
    /// Goes to the power-profiles daemon through the compositor, which is
    /// already talking to it for the bar. `"power-saver"`, `"balanced"` or
    /// `"performance"`, or any name the last `power.update` listed.
    #[serde(rename = "power.profile")]
    PowerProfile { profile: String },

    /// Suspend, reboot or power off, from the bar's power picker.
    ///
    /// All three go to logind: a non-interactive bus call the shell is not in
    /// a position to make itself, so it is routed through the compositor that
    /// already owns the connection the UPower worker keeps open. One message
    /// with a verb rather than three, the way `mpris.control` does it — the
    /// rows differ by one word each. Anything not a name in the list below is
    /// refused, because this is a string from a page and
    /// `org.freedesktop.login1.Manager` has methods a picker has no business
    /// calling.
    ///
    /// Quitting is not one of the verbs. This compositor *is* the session, and
    /// leaving it is a `Request::Quit`, not a word handed to logind — a row
    /// that did both would mean two different things.
    #[serde(rename = "power.action")]
    PowerAction {
        /// `"suspend"`, `"reboot"` or `"poweroff"`.
        action: String,
    },

    /// One key of the on-screen keyboard, pressed or released.
    ///
    /// `keysym` rather than a raw keycode, for the reason `inject_keysym`
    /// exists at all: the shell knows what character or symbol is printed on
    /// the key it drew, and finding a physical key in the client's own
    /// layout that produces it is a lookup this compositor already does for
    /// remote-desktop keyboard injection. Handed straight to `inject_keysym`
    /// — see the long comment there for what "prefer the input-method path"
    /// turned out to mean here and why this compositor does not do that.
    ///
    /// A tap is `pressed: true` immediately followed by `pressed: false`; a
    /// key held down — a finger resting on Backspace — is `true` once and
    /// `false` once, on lift, exactly like a hardware key. Nothing repeats a
    /// character on the shell's side: the seat's own keyboard repeat, already
    /// running for every other key on this desktop, does that once a keysym
    /// has been down past its delay, on the same rate a physical key gets.
    /// Letters are always sent in their base, unshifted form — `a`, not `A` —
    /// with the shell wrapping the pair in a real `Shift_L` press of its own
    /// when the key it drew needs one; see `osk.js` for why that, and not a
    /// second keysym meaning "the same letter, capitalised," is what makes
    /// Shift and Caps Lock work at all through a compositor that can only
    /// press keys, not glyphs.
    #[serde(rename = "osk.key")]
    OskKey {
        /// An X11/XKB keysym — `0x61` for `a`, `0xff08` for Backspace, and so
        /// on. The shell computes these; `xkbcommon-keysyms.h` is the map if
        /// you are adding a key that is not already in `osk.js`.
        keysym: u32,
        pressed: bool,
    },

    /// Look for wireless networks, and keep the shell up to date while it is
    /// looking.
    ///
    /// Sent when the picker opens, and again with `false` when it closes. It
    /// is a request rather than something the compositor does on a timer for
    /// two reasons: a scan is the radio transmitting, and reading the list is
    /// four bus round trips per access point — neither is worth doing while
    /// nothing on screen is asking. Absent `enabled` means yes, so the message
    /// with no body is the one a picker sends to open.
    ///
    /// The answer is a `network.update`, and further ones as NetworkManager
    /// changes its mind about what is out there.
    #[serde(rename = "network.scan")]
    NetworkScan {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        enabled: Option<bool>,
    },

    /// Join a wireless network.
    ///
    /// With no `passphrase` this activates the saved connection
    /// NetworkManager already has, which is what `known` on an access point
    /// means. With one it creates a connection and activates that — the same
    /// thing `nmcli device wifi connect` does, and the only way to join a
    /// network for the first time.
    ///
    /// The passphrase is not kept anywhere in this compositor. It is handed to
    /// NetworkManager, which owns the secret store the rest of the desktop
    /// already reads, and the request is dropped.
    #[serde(rename = "network.connect")]
    NetworkConnect {
        ssid: String,
        /// Absent for a network that is already known, and for an open one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        passphrase: Option<String>,
    },

    /// Leave the wireless network in use.
    ///
    /// The device is deactivated rather than the connection deleted: what
    /// somebody means by leaving a network is not usually forgetting the
    /// passphrase, and there is no way back from the second through this
    /// picker.
    #[serde(rename = "network.disconnect")]
    NetworkDisconnect,

    /// Switch the wireless radio on or off. Absent `enabled` toggles, as
    /// `output.hdr` does.
    #[serde(rename = "network.radio")]
    NetworkRadio {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        enabled: Option<bool>,
    },

    /// Switch the Bluetooth adapter on or off. Absent `enabled` toggles.
    #[serde(rename = "bluetooth.power")]
    BluetoothPower {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        enabled: Option<bool>,
    },

    /// Look for devices, and keep the shell up to date while looking. Absent
    /// `enabled` means yes, so the message with no body is the one a picker
    /// sends to open; `false` is what it sends when it closes.
    ///
    /// Explicit rather than implied, for the reason `network.scan` is a
    /// message at all: discovery is the radio transmitting, and the only thing
    /// that knows whether anybody is looking at the list is the shell that
    /// drew it. The two halves — reading the list and running the radio — are
    /// one message because there is no useful state where they differ.
    #[serde(rename = "bluetooth.scan")]
    BluetoothScan {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        enabled: Option<bool>,
    },

    /// Do something to one Bluetooth device.
    ///
    /// One message with a verb rather than six messages, like
    /// `mpris.control`: every one of them names a device by address and
    /// nothing else, and the difference between them is a word BlueZ already
    /// spells. Anything not in the list below is refused — this is a string
    /// from a page, and `org.bluez.Device1` has methods a picker has no
    /// business calling.
    #[serde(rename = "bluetooth.device")]
    BluetoothDevice {
        /// `AA:BB:CC:DD:EE:FF`, as `bluetooth.update` gave it.
        address: String,
        /// `"pair"`, `"connect"`, `"disconnect"`, `"trust"`, `"untrust"` or
        /// `"forget"`.
        ///
        /// `"connect"` is the one a picker sends for a device somebody tapped:
        /// it pairs first when the device is not paired, trusts it so BlueZ
        /// brings it back on its own, and then connects. The other verbs are
        /// there for the row's own controls.
        action: String,
    },

    /// A row of an open tray menu was chosen.
    ///
    /// The menu is the compositor's: it fetched the layout and the shell drew
    /// what it was handed, so the row is named by the id the application gave
    /// it rather than by anything the shell made up.
    #[serde(rename = "tray.menu.click")]
    TrayMenuClick {
        /// Which item's menu, as `tray.update` named it.
        id: String,
        /// The row, as `tray.menu` named it.
        item: i32,
    },

    /// An open tray menu was dismissed without a choice.
    ///
    /// Applications are told, because a menu that is never closed is one they
    /// believe is still on screen — several rebuild their menu on close, and
    /// one that is never told keeps serving a stale one.
    #[serde(rename = "tray.menu.closed")]
    TrayMenuClosed { id: String },

    /// A key pressed while a tray item's menu is open.
    ///
    /// The shell draws and steers the menu — it holds the rows and the arrow
    /// keys — but `com.canonical.dbusmenu` makes the *host* say what happened
    /// to it, so each key the shell acts on is reported here, naming the row
    /// it happened to. The compositor remembers the highlight and the
    /// submenus left open, passes the change on to the application as
    /// `hovered`, `opened`, `closed` or `clicked`, and closes every open level
    /// when the menu goes away. `enter` and `escape` end the menu, which is
    /// answered with `tray.menu.closed`.
    #[serde(rename = "tray.menu.key")]
    TrayMenuKey {
        /// Which item's menu, as `tray.update` named it.
        id: String,
        /// `"up"`, `"down"`, `"left"`, `"right"`, `"enter"`, `"escape"`
        /// or `"hover"` — the last being the pointer landing on a row rather
        /// than a key at all, reported the same way so the application hears
        /// `hovered` for both. Anything else does nothing rather than guessing.
        key: String,
        /// The row the key happened to, as `tray.menu` named it. Required for
        /// the keys that move or open something; absent for `escape`, which
        /// belongs to the menu rather than to a row.
        #[serde(default)]
        item: Option<i32>,
    },

    /// The wheel turned over a tray item.
    #[serde(rename = "tray.scroll")]
    TrayScroll {
        id: String,
        /// Wheel steps: positive is up, or right for a horizontal wheel.
        /// Clamped to [`MAX_WHEEL_NOTCHES`] at parse time — see there.
        #[serde(deserialize_with = "wheel_notches")]
        delta: i32,
        /// `"vertical"` or `"horizontal"`.
        #[serde(default)]
        orientation: String,
    },

    /// Where the shell has drawn something that belongs above the windows.
    ///
    /// The shell is one buffer *under* the clients, so anything it draws over
    /// one is behind it by construction — a notification, the screen-share
    /// chooser, anything else that floats. Naming the rectangles lets the
    /// compositor draw the same buffer again, cropped to each, in front.
    ///
    /// Sent whole: the list replaces whatever was there, and an empty list
    /// means nothing floats now. `screencast.rect` is the older single-rectangle
    /// form of this and still works.
    #[serde(rename = "shell.overlay")]
    ShellOverlay {
        #[serde(default, deserialize_with = "overlay_rects")]
        rects: Vec<OverlayRect>,
    },

    /// The shell's workspaces, whole, whenever they change.
    ///
    /// Workspaces are the shell's: it decides how many there are, what they
    /// are called and which is on which screen, and the compositor has never
    /// needed to know. `ext-workspace-v1` is a client asking to be told, so
    /// the shell says, and the compositor relays. Sent whole rather than as a
    /// diff because the shell already has the list and reconciling two
    /// halves of one is how they drift apart.
    #[serde(rename = "workspace.list")]
    WorkspaceList {
        #[serde(default, deserialize_with = "workspaces")]
        workspaces: Vec<Workspace>,
    },

    #[serde(rename = "output.configure")]
    OutputConfigure(OutputConfigure),

    #[serde(rename = "output.hdr")]
    OutputHdr {
        /// Absent means the active output.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// Absent *toggles* — what a keybinding wants, and what a settings
        /// panel does not (`src/ipc.c:1321`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        enabled: Option<bool>,
    },

    /// The user accepted an output change, so cancel the pending revert.
    #[serde(rename = "output.confirm")]
    OutputConfirm,

    /// The user did not accept it: put the monitors back now rather than
    /// waiting out the deadline.
    ///
    /// The deadline is the safety net — it is what saves a desk whose screen
    /// went black and can no longer be pointed at. This is the other half,
    /// for the desk where the screen came back and the person looking at it
    /// can see that the mode is wrong: twelve seconds of a squashed picture
    /// with a dialog on it is a long time to sit through when the answer is
    /// already known. Nothing pending is not an error, because the deadline
    /// may have fired a moment before the click.
    #[serde(rename = "output.revert")]
    OutputRevert,

    #[serde(rename = "output.active")]
    OutputActive { name: String },

    /// Replace the live gestures captured for the shell. Ownership is decided
    /// at begin, so replacing this does not alter a sequence already underway.
    /// Bounded to [`MAX_GESTURE_CAPTURES`] like `workspace.list`: the handler
    /// sorts/dedups/copies the whole list into retained state, while the shell
    /// sends at most a couple of entries — only two gesture kinds exist.
    #[serde(rename = "gesture.capture")]
    GestureCapture {
        #[serde(default, deserialize_with = "gesture_captures")]
        gestures: Vec<GestureCaptureSpec>,
    },

    #[serde(rename = "output.query")]
    OutputQuery,

    /// Headless-only: plug a virtual monitor. Rejected on a real session.
    #[serde(rename = "output.test_add")]
    OutputTestAdd,

    /// Headless-only: unplug one. Absent name means the first output.
    #[serde(rename = "output.test_remove")]
    OutputTestRemove {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },

    /// A runtime keybinding. Additive and expendable — binds that must survive
    /// a broken shell belong in the config file.
    #[serde(rename = "bind.add")]
    BindAdd { chord: String, action: String },

    /// Ask the shell to do something, as a keybinding would.
    ///
    /// Every other request here is the shell talking to the compositor. This
    /// one goes the other way and is the only one that does: it is re-emitted
    /// as the `shell.command` event a bound chord already produces, so the
    /// shell cannot tell the two apart and needs no code for it.
    ///
    /// It exists because the layout is entirely the shell's and, until now,
    /// keyboard input was the only thing that could reach it. Anything wanting
    /// to switch a workspace, focus the next monitor or change the layout
    /// model had to be a person pressing a key — which leaves a benchmark
    /// unable to put a window on a chosen screen, and a test unable to drive
    /// any of it. `bind.add` is not an answer: it binds a chord, and nothing
    /// here can press one.
    ///
    /// Deliberately the whole verb set and not a chosen few. The shell already
    /// ignores commands it does not recognise — `handleShellCommand` warns and
    /// returns — so the compositor validating a list here would be a second
    /// place to keep in step with `data/shell/commands.js`, and it has no way
    /// to know what a given shell understands.
    #[serde(rename = "shell.command")]
    ShellCommand {
        command: String,
        #[serde(default, deserialize_with = "shell_command_args")]
        args: Vec<String>,
    },

    /// Run a shell command on the host, out from under the compositor.
    ///
    /// The bridge the bar's widgets use to *do* something: open a directory in
    /// the default file manager, open a place in a browser, or drive the audio
    /// sink through `wpctl`. The shell page cannot spawn a process itself — it
    /// is a sandboxed web view — so it asks the compositor, which runs the line
    /// through the same `/bin/sh` path a keybinding's `exec` uses. The caller
    /// composes the exact command line; the compositor just runs it.
    ///
    /// Not a privilege escalation: this socket already runs keybindings through
    /// `shell.command`, which can execute anything, and it is 0600.
    #[serde(rename = "shell.exec")]
    ShellExec { command: String },

    /// Ask the compositor to sample the status bar's numbers again now,
    /// rather than waiting for the next two-second tick.
    ///
    /// An audio widget uses this after it has driven the sink through `wpctl`
    /// — scrolled the volume or toggled mute — so the change appears on screen
    /// immediately. Without it the display lags up to two seconds, which makes
    /// a mute that worked look like one that did not.
    #[serde(rename = "status.refresh")]
    StatusRefresh,

    /// Change the volume of the default sink or source, and re-sample the bar
    /// once it has actually changed.
    ///
    /// The shell used to do this itself: `shell.exec wpctl set-volume …`
    /// followed by `status.refresh`. Both are true and the pair is a race —
    /// `shell.exec` spawns and returns, so the refresh samples the sink before
    /// the child that changes it has run. What that looks like is a volume
    /// that scrolls and a bar that shows the old number for up to two seconds,
    /// which reads as the scroll having missed.
    ///
    /// Here the compositor runs the change to completion and samples after, so
    /// the ordering is not a matter of timing. It is also the compositor's own
    /// business: the same `wpctl` it already samples with, for a widget it
    /// draws itself — the shell needs no way to run programs for this.
    #[serde(rename = "status.volume")]
    StatusVolume {
        /// Which node: `"sink"` for the speakers, `"source"` for the
        /// microphone. Anything else is refused.
        target: String,
        /// Percentage points to add, negative to subtract. Absent, or zero,
        /// changes no volume — which is what a mute-only message is.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        delta: Option<i32>,
        /// Toggle the mute state of that node. Applied after `delta`, so one
        /// message can do both.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        mute: bool,
    },

    /// Move the pointer, in the layout's own coordinates.
    ///
    /// For driving the desktop from a script: a test that wants to know
    /// whether a notification can be clicked has to be able to click it, and
    /// there is no other way in. Everything a real pointer does goes through
    /// the same path — the hit test, the focus, the shell's overlays — so what
    /// this exercises is what a hand exercises.
    ///
    /// Not a privilege escalation: this socket already runs keybindings
    /// through `shell.command`, which can execute anything, and it is 0600.
    #[serde(rename = "input.pointer")]
    InputPointer { x: f64, y: f64 },

    /// Press or release a pointer button, at wherever the pointer is.
    ///
    /// `button` is an evdev code — 272 is left, 273 right, 274 middle — which
    /// is what the compositor receives from libinput and what the shell is
    /// written against.
    #[serde(rename = "input.button")]
    InputButton {
        button: u32,
        #[serde(default = "yes")]
        pressed: bool,
    },

    /// Press or release a key, by evdev keycode.
    ///
    /// The same codes libinput reports — 29 is left control, 56 left alt, 34
    /// is `g` — because that is what the compositor's own key path takes, and a
    /// scripted chord has to go through the filter that decides what a chord
    /// means.
    #[serde(rename = "input.key")]
    InputKey {
        keycode: u32,
        #[serde(default = "yes")]
        pressed: bool,
    },

    /// Turn the pointer's wheel, in notches on either axis.
    ///
    /// Notches rather than pixels, positive right and positive up — the
    /// convention `tray.scroll` shares, and the one this compositor's own
    /// `WheelUp` binding reads a physical wheel as. Each notch goes out as
    /// one detent: the fifteen units of axis distance libinput reports for a
    /// wheel click and the hundred and twenty a modern client counts, which
    /// is the same conversion remote-desktop discrete scroll goes through.
    ///
    /// A message that moves neither axis — both fields absent, or zero — is
    /// a no-op rather than a refusal: zero notches is a thing a loop can
    /// compute its way into, and it is not a mistake worth an error event.
    ///
    /// Each axis is clamped to [`MAX_WHEEL_NOTCHES`] at parse time — see
    /// there for why that bound, and why clamping rather than refusing.
    #[serde(rename = "input.scroll")]
    InputScroll {
        /// Notches horizontally: positive is right.
        #[serde(default, deserialize_with = "wheel_notches")]
        dx: i32,
        /// Notches vertically: positive is up.
        #[serde(default, deserialize_with = "wheel_notches")]
        dy: i32,
    },

    #[serde(rename = "quit")]
    Quit,

    /// Set the window gaps at runtime, as the `gaps` block in the config
    /// file.
    ///
    /// The shell reads the gaps from the `--gap` (inner) and `--gap-outer`
    /// CSS custom properties, so this updates the compositor's `Config` and
    /// re-sends it, exactly as a config reload would — without touching the
    /// file on disk. Useful for a keybinding, a settings panel, or a script
    /// that wants to try a value before editing the config file.
    ///
    /// Every field is optional; only the ones given are changed. A gap of
    /// zero is deliberate (no spacing at all) and accepted; a negative gap is
    /// rejected.
    #[serde(rename = "config.gaps")]
    ConfigGaps {
        /// Pixels between adjacent windows, as `gaps.inner`. Negative values
        /// are rejected.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        inner: Option<i32>,
        /// Pixels of extra space around the output edge, as `gaps.outer`.
        /// Negative values are rejected.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outer: Option<i32>,
        /// Drop the inner gap for a lone window, as `gaps.smart`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        smart: Option<bool>,
    },

    /// Set the window border at runtime, as the `border` block in the config
    /// file.
    ///
    /// The same path as `config.gaps`: the compositor's `Config` is updated
    /// and re-sent, and the shell lands the radius on the `--window-radius`
    /// custom property. Unlike the gaps this is not the shell's business
    /// alone — the compositor crops each client to the corners the shell
    /// draws — so the number is read on both sides of the same message.
    ///
    /// Every field is optional; only the ones given are changed. A radius of
    /// zero is deliberate (square corners); a negative one is rejected.
    #[serde(rename = "config.border")]
    ConfigBorder {
        /// The corner radius in logical pixels, as `border.radius`. Negative
        /// values are rejected.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        radius: Option<i32>,
        /// How thick the border is, in logical pixels, as `border.width`.
        /// Zero is no border; negative values are rejected.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        width: Option<i32>,
        /// Square the corners of a lone window, as `border.smart`. Absent
        /// here leaves whatever is set; absent from the *config* means the
        /// setting follows `gaps.smart`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        smart: Option<bool>,
        /// Drift the focused border through dim hues, as `border.animated`.
        /// Absent leaves whatever is set.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        animated: Option<bool>,
    },

    /// Set the wallpaper at runtime, as the `wallpaper` and `wallpaper_mode`
    /// keys in the config file.
    ///
    /// The same path as `config.gaps`: the compositor resolves what it is
    /// given, updates its `Config` and re-sends it, and the shell paints the
    /// picture as the desktop background. Nothing is written to disk, so this
    /// is what a wallpaper cycler, a settings panel or a keybinding uses — a
    /// new picture every hour costs one message and no config reload.
    ///
    /// Both fields are optional and only the ones given change, so the mode
    /// can be switched without naming the picture again and the other way
    /// round.
    #[serde(rename = "config.wallpaper")]
    ConfigWallpaper {
        /// A path or a URL for the image, as `wallpaper` in the config file.
        /// A local path is checked and rejected if it is not there — a
        /// wallpaper that silently does not appear is the failure this exists
        /// to avoid.
        ///
        /// The empty string takes the wallpaper away and leaves the shell's
        /// own background, which is the only way back to it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        /// How it is fitted: `fill`, `fit`, `stretch`, `center` or `tile`, as
        /// `wallpaper_mode`. An unknown mode is rejected rather than
        /// defaulting.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<String>,
    },

    /// Set the selected wallpaper extension's options at runtime, as
    /// `wallpaper_options` in the config file.
    ///
    /// The compositor never reads the object — the extension does — so this is
    /// a passthrough: the settings panel draws the extension's own option
    /// schema and writes the values back here, the same path `config.wallpaper`
    /// uses. Nothing is written to disk.
    #[serde(rename = "config.wallpaper_options")]
    ConfigWallpaperOptions {
        /// The full options object handed to the extension. Absent clears it,
        /// which the extension sees as an empty object.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "bounded_value_opt"
        )]
        options: Option<serde_json::Value>,
    },

    /// Set the colour scheme applications are told to draw themselves in, as
    /// `dark_mode` in the config file.
    ///
    /// Not the same kind of setting as its three neighbours above, and worth
    /// saying why it is spelled like them anyway. The gaps, the border and the
    /// wallpaper are the shell's to draw; this one is answered on the bus, in
    /// `org.freedesktop.appearance`'s `color-scheme` and the GNOME theme name
    /// beside it, and what changes is every toolkit application on the desk
    /// rather than anything the page paints. It is here because a settings
    /// panel offering four appearance settings should not have to reach one of
    /// them through a keybinding — `appearance toggle` was the only way in,
    /// and a key that flips a switch cannot be asked to set it.
    ///
    /// Absent *toggles*, on the same terms as `output.hdr`: that is what a
    /// keybinding wants, and a panel drawing a switch sends the state it wants
    /// so that two clicks in a row do not land on whichever value the desk
    /// happened to be on.
    #[serde(rename = "config.dark_mode")]
    ConfigDarkMode {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        enabled: Option<bool>,
    },

    /// Set game mode at runtime, as `game_mode` in the config file. Absent
    /// *toggles*, on the same terms as `config.dark_mode` — what a `game-mode`
    /// keybinding wants. The shell strips animations, hides the bar and pauses
    /// the wallpaper drift while it is on.
    #[serde(rename = "config.game_mode")]
    ConfigGameMode {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        enabled: Option<bool>,
    },

    /// Set when the pointer image leaves the screen, as the `cursor` block in
    /// the config file.
    ///
    /// The same path as `config.gaps`: the compositor's `Hide` state is
    /// updated and re-announced in the `Config` event, without touching the
    /// file on disk. Zero is off (the cursor never hides), which is what a
    /// remote-verification tool wants when it needs the pointer visible in
    /// every capture; any positive millisecond count is the idle deadline.
    ///
    /// Every field is optional; only the ones given are changed. A negative
    /// deadline is rejected.
    ///
    /// A bare `config.cursor` with no fields *toggles* the deadline: on becomes
    /// `0` (never hide) and off becomes `2000` (the shipped default). That is
    /// what a keybinding wants, on the same terms as `config.dark_mode` — and
    /// a panel drawing a switch sends the state it wants.
    #[serde(rename = "config.cursor")]
    ConfigCursor {
        /// Milliseconds without pointer input before the cursor hides, as
        /// `cursor.hide_after_ms`. Zero is off. Negative values are rejected.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hide_after_ms: Option<i64>,
        /// Hide on the next key press, as `cursor.hide_on_key_press`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hide_on_key_press: Option<bool>,
        /// Hide on the next touch, as `cursor.hide_on_touch`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hide_on_touch: Option<bool>,
        /// Which cursor theme to draw, as `cursor.theme`. Takes effect
        /// immediately; the old images are thrown away.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        theme: Option<String>,
        /// How large the cursor is drawn, in pixels, as `cursor.size`. Zero
        /// is rejected: a cursor of no size is not a cursor.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        size: Option<u32>,
        /// Whether keyboard focus follows the pointer, as
        /// `cursor.follow_mouse`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        follow_mouse: Option<bool>,
        /// How far the pointer must travel before focus changes while
        /// following, as `cursor.follow_mouse_threshold`. Negative values
        /// are rejected.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        follow_mouse_threshold: Option<f64>,
        /// How many logical pixels the hover focus test keeps off each side
        /// of a window's box, as `cursor.follow_mouse_shrink`. Negative
        /// values are rejected.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        follow_mouse_shrink: Option<f64>,
        /// Whether the compositor refrains from moving the pointer on its
        /// own, as `cursor.no_warps`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        no_warps: Option<bool>,
        /// Whether a workspace switch warps the pointer to the window focused
        /// there, as `cursor.warp_on_change_workspace`. `0` off, `1` on, `2`
        /// force (ignores `no_warps`). Values above 2 are rejected.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        warp_on_change_workspace: Option<u8>,
    },

    /// Set how the shell animates at runtime, as the `motion` block in the
    /// config file.
    ///
    /// The same path as `config.gaps`: the compositor's `Config` is updated
    /// and re-sent, and the shell lands the pace on `--anim`, `--anim-slow`
    /// and `--ease`. The compositor draws no transitions of its own, so
    /// nothing here needs a redraw.
    ///
    /// Every field is optional; only the ones given are changed. A duration
    /// that is not a finite non-negative number is rejected.
    #[serde(rename = "config.motion")]
    ConfigMotion {
        /// Whether anything animates. `false` is the system's
        /// reduced-motion setting in another form.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        enabled: Option<bool>,
        /// The ordinary transition, in milliseconds. Negative and
        /// non-finite values are rejected.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration: Option<f64>,
        /// The slower transition — entrances and larger moves. Negative and
        /// non-finite values are rejected.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        slow: Option<f64>,
        /// The easing, as any CSS timing function.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ease: Option<String>,
    },

    /// Set how tabbed and stacked containers take new windows at runtime, as
    /// the `group` block in the config file.
    ///
    /// The shell owns the tree, so this is carried across the same way the
    /// gaps are: the compositor's `Config` is updated and re-sent, nothing
    /// here is drawn.
    #[serde(rename = "config.group")]
    ConfigGroup {
        /// Whether a window opened from inside a group joins it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        auto_group: Option<bool>,
    },

    /// Set the bar clock's locale and format at runtime, as the `clock`
    /// block in the config file.
    ///
    /// Carried to the shell the same way the gaps are. Nothing beyond the
    /// type is validated: a language tag the engine has no data for is the
    /// engine's business, and a format string is a template the page
    /// expands. Every field is optional; only the ones given are changed.
    #[serde(rename = "config.clock")]
    ConfigClock {
        /// A BCP 47 language tag — `"de-DE"`, `"en-GB"` — for the month and
        /// weekday names, the date order and the calendar's first day.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        locale: Option<String>,
        /// True for a twelve-hour clock with AM/PM, false for twenty-four
        /// hours. Absent leaves it to the locale.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hour12: Option<bool>,
        /// A strftime-style template for the whole module.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        format: Option<String>,
    },

    /// Set the top bar's mode at runtime, as `bar` in the config file.
    ///
    /// `"auto"` floats the bar while Mod4 is held, `"docked"` pins it, and
    /// `"hidden"` takes it away; the shell decides the rest from the mode
    /// name, so this carries one string the same way `config.wallpaper`
    /// carries its mode.
    #[serde(rename = "config.bar")]
    ConfigBar {
        /// The bar mode, as `bar` in the config file.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<String>,
    },

    /// Whether the floating `auto` bar blurs the windows behind it, as
    /// `bar_blur` in the config file.
    ///
    /// A redraw is part of this one, unlike the gaps: the blur is a
    /// compositor framebuffer effect, so turning it off leaves the bar flat
    /// only once a frame is painted without it.
    ///
    /// Absent *toggles*, on the same terms as `config.dark_mode`.
    #[serde(rename = "config.bar_blur")]
    ConfigBarBlur {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        enabled: Option<bool>,
    },

    /// Replace the bar's extra widgets at runtime, as `bar_widgets` in the
    /// config file.
    ///
    /// Carried as JSON because the widget vocabulary is the file's — the
    /// same tagged objects `bar_widgets` takes. When `bar_items` is present
    /// it wins outright, as in the file: setting the widgets replaces the
    /// additions, and the items override is then left as it was. The status
    /// sampler is reconfigured for what the new list draws, so a widget
    /// taken off the bar stops costing samples.
    ///
    /// The list is retained whole — re-broadcast by `notify_config` and
    /// written to `settings.json` by `config.save` — so it takes the same
    /// size and depth bound as the other retained config values.
    #[serde(rename = "config.bar_widgets")]
    ConfigBarWidgets {
        /// The complete new list, in draw order; an empty array clears it
        /// back to the default bar.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "bounded_value_opt"
        )]
        widgets: Option<serde_json::Value>,
    },

    /// Replace the whole right side of the bar at runtime, as `bar_items`
    /// in the config file.
    ///
    /// The same JSON the file takes: a bare string names a built-in module
    /// and an object names a widget. When present — even empty — the list
    /// replaces the default modules and `bar_widgets` entirely, so an empty
    /// array draws an empty right side rather than changing nothing.
    ///
    /// Retained whole, like `config.bar_widgets`, so it takes the same size
    /// and depth bound.
    #[serde(rename = "config.bar_items")]
    ConfigBarItems {
        /// The complete new list, in draw order.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "bounded_value_opt"
        )]
        items: Option<serde_json::Value>,
    },

    /// Show or hide the welcome logo at runtime, as `logo` in the config
    /// file. Absent *toggles*, on the same terms as `config.dark_mode`.
    #[serde(rename = "config.logo")]
    ConfigLogo {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        enabled: Option<bool>,
    },

    /// Show or hide the first-session tutorial at runtime, as `tutorial` in
    /// the config file. Absent *toggles*, on the same terms as
    /// `config.dark_mode`.
    #[serde(rename = "config.tutorial")]
    ConfigTutorial {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        enabled: Option<bool>,
    },

    /// Set how the tiling tree arranges itself at runtime, as `tiling_mode`
    /// in the config file.
    ///
    /// Carried to the shell rather than acted on: the compositor has no
    /// layout. An unknown mode is rejected rather than landing on the shell
    /// to match nothing and leave the tree manual in silence.
    #[serde(rename = "config.tiling_mode")]
    ConfigTilingMode {
        /// `"manual"`, `"master-stack"`, `"spiral"`, `"bsp"` or `"grid"`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<String>,
    },

    /// Set which layout the desktop uses at runtime, as `layout` in the
    /// config file.
    ///
    /// An unknown name is rejected rather than landing on the shell to
    /// match no model while the keymap was built for one that does not
    /// exist. A name registered by a `layout_extensions` script is
    /// accepted, as in the file.
    #[serde(rename = "config.layout")]
    ConfigLayout {
        /// A built-in layout name or one a `layout_extensions` entry
        /// registered.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        layout: Option<String>,
    },

    /// Replace the user layout scripts at runtime, as `layout_extensions`
    /// in the config file.
    ///
    /// The runtime form is a list of `{"name": ..., "url": ...}` objects —
    /// the file's map with the URLs already resolved, which is the form
    /// the shell loads them in. An empty list clears the registry; if the
    /// layout in use then names something no longer registered, it falls
    /// back to `"tiling"`, as a reload faced with a typo does. An explicit
    /// `"extensions": null` is refused rather than read as absent — absent
    /// leaves the registry alone, and the clear is the empty list.
    #[serde(rename = "config.layout_extensions")]
    ConfigLayoutExtensions {
        /// The complete new registry, in name order.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[serde(deserialize_with = "layout_extensions_opt")]
        extensions: Option<Vec<crate::event::LayoutExtension>>,
    },

    /// Whether directional focus may leave the monitor it is on, at
    /// runtime, as `focus_crosses_outputs` in the config file.
    ///
    /// Both layouts read it, so it travels with the rest of the config
    /// rather than living on one side. Absent *toggles*, on the same terms
    /// as `config.dark_mode`.
    #[serde(rename = "config.focus_crosses_outputs")]
    ConfigFocusCrossesOutputs {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        enabled: Option<bool>,
    },

    /// Set the on-screen keyboard's raising policy at runtime, as `osk` in
    /// the config file.
    ///
    /// `"auto"` lets it raise itself, `"manual"` keeps it down unless
    /// `Mod4+Shift+k` asks, and `"off"` takes it away altogether. Takes
    /// effect immediately, including dropping a keyboard that was pinned
    /// open by hand.
    #[serde(rename = "config.osk")]
    ConfigOsk {
        /// `"auto"`, `"manual"` or `"off"`. Anything else is rejected.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<String>,
    },

    /// Whether the compositor claims the system tray, at runtime, as `tray`
    /// in the config file.
    ///
    /// Applied immediately: turning it off releases the bus names and
    /// empties the bar, so an application sees the tray go away exactly as
    /// it would if the compositor had exited. Absent *toggles*, on the same
    /// terms as `config.dark_mode`.
    #[serde(rename = "config.tray")]
    ConfigTray {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        enabled: Option<bool>,
    },

    /// How many clipboard entries the compositor keeps, at runtime, as
    /// `clipboard_history` in the config file.
    ///
    /// Applied immediately: lowering it drops the oldest entries there and
    /// then, and zero empties the history rather than leaving what is
    /// already in it behind a setting that says it keeps nothing.
    #[serde(rename = "config.clipboard_history")]
    ConfigClipboardHistory {
        /// Entries kept; zero keeps none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<usize>,
    },

    /// Which icon theme tray and launcher icons resolve against, at
    /// runtime, as `icon_theme` in the config file.
    ///
    /// Applied immediately: the tray and launcher caches are emptied,
    /// which is the same thing a reload does when the theme changes, and
    /// what somebody wants after installing icons without restarting.
    #[serde(rename = "config.icon_theme")]
    ConfigIconTheme {
        /// The theme name, searched before `hicolor` as in the file.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        theme: Option<String>,
    },

    /// Replace the desktop theme at runtime, as `theme` in the config file.
    ///
    /// Handed over as parsed JSON rather than re-serialised text so the
    /// shell does not parse twice, exactly as the file provides it. Taken
    /// whole: there is no per-key merge because the file does not merge
    /// either.
    #[serde(rename = "config.theme")]
    ConfigTheme {
        /// The new theme, as the file's `theme` value.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "bounded_value_opt"
        )]
        value: Option<serde_json::Value>,
    },

    /// Replace the window rules at runtime, as `rules` in the config file.
    ///
    /// Handed over as parsed JSON the same way `config.theme` is. Presence
    /// replaces the whole set; an empty array clears it. A reload that
    /// introduces a capture denial tightens windows still awaiting their
    /// resolved capture answer, and this does the same — one that already
    /// carries an explicit answer keeps it.
    #[serde(rename = "config.rules")]
    ConfigRules {
        /// The new rule set, as the file's `rules` value.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "bounded_value_opt"
        )]
        value: Option<serde_json::Value>,
    },

    /// Replace the layer-shell rules at runtime, as `layer_rules` in the
    /// config file.
    ///
    /// The same JSON the file takes, compiled before anything is changed:
    /// a set that does not compile is rejected whole rather than leaving
    /// the new opacity on the old capture policy. An empty array clears
    /// the set.
    #[serde(rename = "config.layer_rules")]
    ConfigLayerRules {
        /// The new ordered rule set, as the file's `layer_rules` value.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "bounded_value_opt"
        )]
        rules: Option<serde_json::Value>,
    },

    /// Set who draws the window frame at runtime, as `decorations` in the
    /// config file.
    ///
    /// `"client"` hands the frame back to the application; anything else —
    /// including a value nobody recognises — keeps it here, which is what
    /// the file says. The desktop's advertised default moves with it, so a
    /// client that probes the manager and one that asks per-surface still
    /// get the same answer.
    #[serde(rename = "config.decorations")]
    ConfigDecorations {
        /// `"client"` for client-side frames, anything else for server-side.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<String>,
    },

    /// Replace the numbered-workspace rules at runtime, as `workspaces` in
    /// the config file.
    ///
    /// The file's map form, number to rule. Validated the same way the file
    /// is: an unknown layout or tiling mode on one workspace is dropped
    /// to the global inheritance and a negative gap is ignored, rather
    /// than the whole message refused — a typo on one line should not
    /// take the other seven with it. An empty object clears the rules.
    #[serde(rename = "config.workspaces")]
    ConfigWorkspaces {
        /// The new rule set, as the file's `workspaces` value.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "bounded_value_opt"
        )]
        rules: Option<serde_json::Value>,
    },

    /// Set the compositor-side opacity multipliers at runtime, as the
    /// `opacity` block in the config file.
    ///
    /// Multiplied by the shell's own per-window opacity at render time, so
    /// a redraw is part of this one. Every field is optional; only the
    /// ones given are changed. A multiplier that is not a finite
    /// non-negative number is rejected.
    #[serde(rename = "config.opacity")]
    ConfigOpacity {
        /// Multiplier for the focused window.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        active: Option<f64>,
        /// Multiplier for windows without keyboard focus.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        inactive: Option<f64>,
        /// Multiplier used instead while fullscreen.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fullscreen: Option<f64>,
    },

    /// Set when the session locks and when the outputs go dark at runtime, as
    /// the `idle` block in the config file.
    ///
    /// The same path as `config.gaps`: the compositor's copy is updated and
    /// re-announced in the `config` event — except the deadlines are not the
    /// shell's to keep: changing one re-arms the idle timers, so a deadline
    /// turned on while the desk has been quiet for an hour gives a full
    /// period rather than firing on the next tick, and `refresh_idle_inhibit`
    /// runs again because the policy may just have turned on or off.
    ///
    /// Every field is optional; only the ones given are changed. A negative
    /// deadline is rejected.
    #[serde(rename = "config.idle")]
    ConfigIdle {
        /// Seconds of inactivity before the session locks, as
        /// `idle.lock_after`. Zero is off. Negative values are rejected.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lock_after: Option<i64>,
        /// Seconds before the outputs are turned off, as
        /// `idle.blank_after`. Zero is off. Negative values are rejected.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        blank_after: Option<i64>,
        /// Seconds the outputs stay black after a lock is asked for before it
        /// locks, as `idle.lock_delay`. Zero is off. Negative values are
        /// rejected.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lock_delay: Option<i64>,
        /// The locker to run, as `idle.lock_command`. The empty string takes
        /// the external locker away and puts back the lock screen the shell
        /// draws.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lock_command: Option<String>,
        /// Seconds of inactivity before the panel starts to dim, as
        /// `idle.dim_after`. Zero is off. Negative values are rejected.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dim_after: Option<i64>,
        /// The brightness the dim ramps down to (0..1), as `idle.dim_floor`.
        /// Out-of-range values are rejected.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dim_floor: Option<f64>,
    },

    /// Set what closing the laptop lid does at runtime, as `lid` in the
    /// config file.
    ///
    /// The same path as `config.gaps`: the compositor's `Config` is updated
    /// and re-sent. The power worker is told too, because a lid policy can
    /// keep it alive with no battery widget on the bar — turning the policy
    /// off has to stop it, and turning it on has to start it, there and then.
    /// A desktop has no lid, so the setting never fires there.
    #[serde(rename = "config.lid")]
    ConfigLid {
        /// `"ignore"`, `"lock"`, `"blank"` or `"suspend"`, as `lid` in the
        /// config file. Anything else is rejected rather than ignored.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        action: Option<String>,
    },

    /// Set the seat's keymap at runtime, as the `keyboard` block in the
    /// config file.
    ///
    /// The same path as `config.gaps`, except a keymap cannot be changed in
    /// place: the seat's keyboard is replaced, which recompiles the xkb
    /// keymap, and a keymap xkb refuses leaves the old one standing and the
    /// whole message rejected. Every field is optional; only the ones given
    /// are changed, and the empty string takes one back to the xkb default.
    /// A repeat rate or delay of zero or below is rejected.
    #[serde(rename = "config.keyboard")]
    ConfigKeyboard {
        /// The xkb layout, as `keyboard.layout`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        layout: Option<String>,
        /// The xkb variant, as `keyboard.variant`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        variant: Option<String>,
        /// The xkb options, as `keyboard.options`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        options: Option<String>,
        /// The xkb rules file, as `keyboard.rules`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rules: Option<String>,
        /// The xkb model, as `keyboard.model`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        /// Key repeats a second, as `keyboard.repeat_rate`. Zero and negative
        /// values are rejected.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        repeat_rate: Option<i32>,
        /// Milliseconds before the first repeat, as `keyboard.repeat_delay`.
        /// Zero and negative values are rejected.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        repeat_delay: Option<i32>,
    },

    /// Set libinput settings for one device at runtime, as one entry of the
    /// `input` block in the config file.
    ///
    /// The same path as `config.gaps`, except the message has to name the
    /// device it means: `vendor:product:name`, the same key the file uses,
    /// with `*` for every device. Only the fields given are changed on that
    /// device's entry — an entry that does not exist yet is created, and one
    /// that does keeps the fields the message did not name — and the devices
    /// already connected are reconfigured at once, as a reload would.
    /// Invalid values are rejected whole.
    #[serde(rename = "config.input")]
    ConfigInput {
        /// Which device this is for: `vendor:product:name`, or `*` for all.
        /// An empty name is rejected.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device: Option<String>,
        /// Tap the touchpad to click, as `tap`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tap: Option<bool>,
        /// Tap and drag, as `tap_drag`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tap_drag: Option<bool>,
        /// Natural (reversed) scroll direction, as `natural_scroll`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        natural_scroll: Option<bool>,
        /// Left-handed mode, as `left_handed`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        left_handed: Option<bool>,
        /// Middle-click emulation, as `middle_emulation`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        middle_emulation: Option<bool>,
        /// Disable the device while typing, as `disable_while_typing`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        disable_while_typing: Option<bool>,
        /// Acceleration speed in libinput's normalized range, -1 to 1, as
        /// `accel_speed`. Anything outside it is rejected.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        accel_speed: Option<f64>,
        /// `adaptive` or `flat`, as `accel_profile`. Anything else is
        /// rejected.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        accel_profile: Option<String>,
        /// `button_areas` or `clickfinger`, as `click_method`. Anything else
        /// is rejected.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        click_method: Option<String>,
        /// `none`, `two_finger`, `edge` or `on_button_down`, as
        /// `scroll_method`. Anything else is rejected.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scroll_method: Option<String>,
        /// What a scroll is multiplied by, as `scroll_factor`. May be
        /// negative to reverse the direction; zero and non-finite values are
        /// rejected.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scroll_factor: Option<f64>,
        /// Send discrete steps for a touchpad's continuous scroll, as
        /// `emulate_discrete_scroll`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        emulate_discrete_scroll: Option<bool>,
        /// The button scrolling is pinned to while `scroll_method` is
        /// `on_button_down`, as `scroll_button`. An evdev button code, not an
        /// X11 one — the middle button is 274 here and 2 on the X11 side — so
        /// anything read off an X11 mapping needs translating. Absent lets
        /// libinput choose; zero disables button scrolling.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scroll_button: Option<u32>,
        /// Whether the scroll button toggles scroll mode rather than being
        /// held, as `scroll_button_lock`. Only does anything while
        /// `scroll_method` is `on_button_down` with a button set.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scroll_button_lock: Option<bool>,
        /// Drag with three fingers down instead of a tap followed by a drag,
        /// as `drag_3fg`. The same device setting `tap_drag` programs, so the
        /// two share one state.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        drag_3fg: Option<bool>,
    },

    /// Set what a notification that names no sound of its own sounds like at
    /// runtime, and how many the centre keeps, as the `notifications` block
    /// in the config file.
    ///
    /// The same path as `config.gaps`: the compositor's `Config` is updated
    /// and re-sent. Unlike the gaps the sound player and the history are the
    /// compositor's own, so they are re-read too — a reload that lowers the
    /// history drops the oldest entries there and then, and this does the
    /// same. Every field is optional; only the ones given are changed. A
    /// blank sound file or name is silence.
    #[serde(rename = "config.notifications")]
    ConfigNotifications {
        /// A path to a sound file, played as given, as
        /// `notifications.sound_file`. The empty string takes the sound away.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sound_file: Option<String>,
        /// A name from the sound naming specification, as
        /// `notifications.sound_name`. Ignored when `sound_file` is set. The
        /// empty string takes the sound away.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sound_name: Option<String>,
        /// How many notifications the centre keeps, as
        /// `notifications.history`. Zero keeps nothing.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        history: Option<usize>,
        /// Whether notification popups are kept off the screen by hand, as
        /// `notifications.dnd`. The shell draws them, so it is handed the
        /// change through the re-sent `config`; the compositor carries the
        /// value so `config.save` writes it down.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dnd: Option<bool>,
    },

    /// Set the screen magnifier's step and ceiling at runtime, as the
    /// `magnify` block in the config file.
    ///
    /// The same path as `config.gaps`: the compositor's `Config` is updated
    /// and re-sent. A lowered ceiling below where the screen currently is
    /// brings the picture back down to meet it, as a reload does. Every field
    /// is optional; only the ones given are changed. A step or ceiling that
    /// is not a finite positive number is rejected; the effective values —
    /// clamped to the smallest worth having and the zoom ceiling — are what
    /// the `config` event carries.
    #[serde(rename = "config.magnify")]
    ConfigMagnify {
        /// What one press of zoom-in adds, as `magnify.step`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        step: Option<f64>,
        /// The largest zoom the chords will reach, as `magnify.max`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max: Option<f64>,
    },

    /// Write the runtime settings out, so they survive the next start.
    ///
    /// Everything above this deliberately does not touch the disk, which is
    /// right for a wallpaper cycler and wrong for a settings panel: a panel
    /// whose every change is lost at the next restart is not a settings panel.
    /// So the durability is one explicit request rather than a side effect of
    /// each setter, and it writes an overlay of its own —
    /// `settings.json` beside the config file — rather than editing the
    /// config file. See `crate::settings` in the compositor for why that
    /// choice and not the obvious one.
    ///
    /// Answered with `config.saved` naming the file, or with an `error` if it
    /// could not be written.
    #[serde(rename = "config.save")]
    ConfigSave,

    /// Ask for the currently discovered user shell extensions (`extensions.list`).
    #[serde(rename = "extensions.query")]
    ExtensionsQuery,

    /// Re-scan user shell extensions on disk and trigger live hot-reload.
    /// When `id` is set, forces a revision bump for that extension; when absent,
    /// forces a reload of every active extension. An explicit `"id": null` is
    /// refused rather than read as absent, as on the forget messages.
    #[serde(rename = "extensions.reload")]
    ExtensionsReload {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[serde(deserialize_with = "id_not_null")]
        id: Option<String>,
    },

    /// Adjust user shell extension policy at runtime without editing the config
    /// file. Omitted fields keep their current value. An explicit
    /// `"enable": null` / `"disable": null` is refused rather than read as
    /// absent; the empty list is the value that empties a policy list.
    #[serde(rename = "config.extensions")]
    ConfigExtensions {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        enabled: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hot_reload: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[serde(deserialize_with = "extension_names_opt")]
        enable: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[serde(deserialize_with = "extension_names_opt")]
        disable: Option<Vec<String>>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ViewLayout {
    #[serde(deserialize_with = "view_id")]
    pub id: u32,

    /// Absent fields keep the view's current geometry (`src/ipc.c:833`).
    ///
    /// Serialising only: the flattening is cheap in that direction, but a
    /// flattened field cannot be *read* without buffering the whole body, so
    /// deserialisation goes through [`ViewLayoutWire`] instead.
    #[serde(flatten)]
    pub box_: PartialBox,

    /// Draw the window shrunk without resizing its client. The overview needs
    /// every window on screen at once, and plenty of clients have a minimum
    /// size larger than a thumbnail. Clamped to `0.0..=1.0`, with anything
    /// outside that treated as 1.0 (`src/ipc.c:853`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scale: Option<f64>,

    /// The part of the window actually on its output. Absent means all of it,
    /// which is the ordinary tiled case. Absent *fields* fall back to the
    /// resolved layout box, not to the view's current clip (`src/ipc.c:862`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clip: Option<PartialBox>,

    /// The frame the shell drew around this window — border and all — where
    /// that frame has to be drawn above the windows beneath it.
    ///
    /// The shell is one buffer under the whole desktop, so everything it paints
    /// is behind every client surface. A tiled border is never noticed, because
    /// it falls in the gap between two windows where there is no surface to
    /// hide it. A floating window sits *over* another window, and its border
    /// lands inside that window's hole — where the client's own surface covers
    /// it, which is a floating window drawn with no border at all.
    ///
    /// Naming the rectangle lets the compositor draw that piece of the shell
    /// again, above the windows this one is stacked over. Absent for a window
    /// that needs nothing of the sort, which is most of them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame: Option<crate::geometry::Box>,

    /// Whether the shell is floating this window rather than tiling it.
    ///
    /// The shell owns layout, but not stacking: the stack lives in the
    /// compositor's `Space`, which is what the renderer draws from and what a
    /// click is tested against. A floating window that fell behind a tiled one
    /// is invisible to both, so the compositor has to know which windows are
    /// floating to keep them above the rest — and the shell is the only thing
    /// that knows.
    ///
    /// Absent means tiled, which is most windows and every window a shell that
    /// never sets it sends.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub floating: bool,

    /// Whether the frame the shell drew around this window has square corners,
    /// whatever `border.radius` says.
    ///
    /// The compositor crops each client to the corner the page drew, and only
    /// the shell knows when it did not draw one: smart radius squares the lone
    /// window on a workspace, because a rounded window against the edge of the
    /// screen is four notches of wallpaper in the corners of the monitor. That
    /// is a question about the layout, and the layout is the shell's.
    ///
    /// Absent means the configured corner, which is every other window.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub square: bool,
}

/// The wire form of a [`ViewLayout`]: `PartialBox`'s four coordinates spliced
/// in at the top level instead of nested behind one name.
///
/// `box_` reaches the wire flattened, and `#[serde(flatten)]` is only cheap in
/// the serialising direction. Deserialising one collects the whole object into
/// a `Content` tree before `box_` sees a field of it, which is two heap
/// allocations for a message that carries no heap at all — and `view.layout` is
/// the one message the shell sends for every window it lays out. Reading the
/// flat shape straight into this struct allocates nothing.
///
/// A field added to [`ViewLayout`] has to be added here too, or the `From` below
/// will not compile — the flattening is a wire detail, so there is nothing else
/// that would notice.
#[derive(Deserialize)]
struct ViewLayoutWire {
    #[serde(deserialize_with = "view_id")]
    id: u32,
    #[serde(default)]
    x: Option<i32>,
    #[serde(default)]
    y: Option<i32>,
    #[serde(default)]
    width: Option<i32>,
    #[serde(default)]
    height: Option<i32>,
    #[serde(default)]
    scale: Option<f64>,
    #[serde(default)]
    clip: Option<PartialBox>,
    #[serde(default)]
    frame: Option<Box>,
    #[serde(default)]
    floating: bool,
    #[serde(default)]
    square: bool,
}

impl From<ViewLayoutWire> for ViewLayout {
    fn from(wire: ViewLayoutWire) -> Self {
        Self {
            id: wire.id,
            box_: PartialBox {
                x: wire.x,
                y: wire.y,
                width: wire.width,
                height: wire.height,
            },
            scale: wire.scale,
            clip: wire.clip,
            frame: wire.frame,
            floating: wire.floating,
            square: wire.square,
        }
    }
}

impl<'de> Deserialize<'de> for ViewLayout {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        ViewLayoutWire::deserialize(deserializer).map(Into::into)
    }
}

impl ViewLayout {
    /// Resolve the wire message against the view's current geometry.
    ///
    /// Returns `None` for a degenerate box, which the C build drops without
    /// reporting an error (`src/ipc.c:839`).
    pub fn resolve(&self, current: Box) -> Option<Resolved> {
        let box_ = self.box_.resolve(current);
        if !box_.is_valid() {
            return None;
        }

        // Out-of-range is not an error, it is 1.0. A shell mid-animation can
        // overshoot and should not have the frame rejected for it.
        let scale = match self.scale {
            Some(s) if s > 0.0 && s <= 1.0 => s,
            _ => 1.0,
        };

        Some(Resolved {
            box_,
            scale,
            // Note the fallback: an absent clip field resolves against the new
            // layout box, so a clip of `{}` means "the whole window".
            clip: self.clip.map(|c| c.resolve(box_)),
        })
    }
}

/// A [`ViewLayout`] with every default filled in.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Resolved {
    pub box_: Box,
    pub scale: f64,
    pub clip: Option<Box>,
}

/// The name of the message the shell sends for every window it lays out.
const VIEW_LAYOUT: &str = "view.layout";

/// The `type` member of one message, read without buffering anything.
///
/// serde's internally tagged enums cannot do this and then hand the object to a
/// variant's deserializer: the tag may come after the fields it names, and a
/// JSON `MapAccess` cannot rewind — so the derive collects the whole object
/// into a `Content` tree first, which is heap taken before any field is read.
/// Reading the tag on its own first is what makes the decode below possible
/// without that.
///
/// `&str` borrows out of the input rather than allocating, so this reads the
/// tag for nothing. A `type` that needs unescaping does not borrow, and a
/// message whose root is not an object does not either; both come back as
/// `None`, which leaves the caller on the path that already reports them.
///
/// `lib.rs`'s `type_header` reads the same member for a message that has
/// already been refused, and hands the name back by value — the right trade
/// there, where a name is about to be put in an error, and the wrong one here,
/// where the point is to not allocate at all.
fn wire_type(bytes: &[u8]) -> Option<&str> {
    #[derive(Deserialize)]
    struct Tag<'a> {
        #[serde(rename = "type", borrow)]
        type_: &'a str,
    }

    serde_json::from_slice::<Tag<'_>>(bytes)
        .ok()
        .map(|tag| tag.type_)
}

/// A reusable searcher for [`VIEW_LAYOUT`], built once per process.
///
/// `memchr::memmem::Finder` picks its packed-pair strategy (SIMD on
/// supported targets, Two-Way with a memchr prefilter elsewhere) when it is
/// constructed, so reusing one searcher keeps that choice — and its cost —
/// out of every message. The needle is a `&'static str`, so the finder can
/// live behind an `OnceLock` and borrow it for the life of the process.
fn view_layout_finder() -> &'static memchr::memmem::Finder<'static> {
    static FINDER: std::sync::OnceLock<memchr::memmem::Finder<'static>> =
        std::sync::OnceLock::new();
    FINDER.get_or_init(|| memchr::memmem::Finder::new(VIEW_LAYOUT.as_bytes()))
}

/// Decode a `view.layout` message — tag and all — without the tagged enum.
///
/// `data/shell/geometry.js` sends one of these per window per frame while a
/// layout is moving, which makes it the hot request by an order of magnitude,
/// and the message itself carries no heap: an `id`, four coordinates and three
/// optional extras. Going through [`Request`] costs three allocations — two for
/// the flatten's `Content` tree alone — to produce a value that fits in a few
/// dozen bytes of stack.
///
/// Reading the tag first and then decoding the body straight into
/// [`ViewLayout`] costs none: two passes over a hundred-odd bytes rather than
/// the allocator's time. Anything this cannot vouch for — another message
/// type, a body that does not fit, a tag the parser has to unescape — returns
/// `None`, and [`crate::parse`] falls back to the enum, which is also where the
/// error message for a malformed layout comes from.
pub fn decode_view_layout(bytes: &[u8]) -> Option<ViewLayout> {
    // The name has to appear in the bytes of any message this is for, and in
    // no other message the shell sends as its `type`. Gate on that with the
    // reused memchr-backed substring searcher rather than a per-offset
    // `windows()` scan: the framing layer lets a message run to 1 MiB
    // (`session.save`, `shell.overlay`), and the naive scan pays a comparison
    // at every offset of every non-layout message before falling back, where
    // the searcher scans with a memchr-led packed-pair prefilter in linear
    // time. Reading the tag with the JSON parser costs about two thirds of a
    // whole `Request` decode, so this keeps the two passes below off the
    // other 149 message types, which are not the ones being optimised here,
    // and costs the layout message almost nothing. The gate stays a
    // substring test, not a tag test: `wire_type` below still owns the
    // decision, and a `view.layout` named anywhere else (a `shell.command`
    // payload, say) passes the gate and is declined there.
    view_layout_finder().find(bytes)?;

    if wire_type(bytes)? != VIEW_LAYOUT {
        return None;
    }
    serde_json::from_slice(bytes).ok()
}

/// A rectangle of the shell that belongs above the windows.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct OverlayRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    /// Drawn above the windows, but not in the way of the pointer.
    ///
    /// An overlay normally takes the click: a notification over a window is
    /// visible, so a click on it is a click on the notification and not on
    /// whatever it covers. The bar under `auto` is the exception. It is only
    /// on screen while Mod4 is held, and Mod4 is also the modifier every
    /// window gesture is on — so a bar that took the pointer took every
    /// Mod4+click and Mod4+drag in the strip it floats over, and a window
    /// dragged up there could no longer be focused, moved or resized. The bar
    /// loses nothing by declining them: a click there is a Mod4+click, which
    /// the compositor keeps for the gesture and never forwards to the shell.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub passthrough: bool,
    /// Takes the press but leaves the keyboard's focus where it is.
    ///
    /// The on-screen keyboard is what this exists for. It floats above the
    /// windows and is pressed like any other overlay, but what its keys send
    /// is typed into whatever holds the keyboard *now* — `osk.key` reaches
    /// the focused client — so a press that took the keyboard for the page
    /// would type into the page and cancel the text-input the keyboard is
    /// raised for. An overlay without this flag takes the keyboard when it
    /// is pressed, which is what clicking into the launcher's input means to
    /// anybody: this flag is for the panels that press keys rather than
    /// receive them. Only meaningful on a rectangle that is not
    /// `passthrough` — there the press belongs to the window behind.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub keep_focus: bool,
    /// Blur the windows behind this rectangle, the way a client does through
    /// `ext-background-effect-v1`.
    ///
    /// The shell is not a client and cannot ask for itself: it is one buffer
    /// the compositor draws, and the part that floats over the windows has no
    /// blur-region metadata of its own. This is that metadata, for the pieces
    /// of the page that are meant to be glass — the bar, a notification, a
    /// dialog.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub blur: bool,
}

/// One of the shell's workspaces, as an outside client sees it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Workspace {
    /// The shell's own identifier, stable for the life of the workspace. It
    /// goes out on the wire as `ext_workspace_handle_v1.id`, which is what a
    /// bar uses to tell one workspace from another across a restart.
    pub id: String,
    /// What to show. Absent is allowed by the protocol; a name nobody set is
    /// better empty than invented.
    #[serde(default)]
    pub name: String,
    /// Which screen it belongs to, by output name. Absent means it belongs to
    /// no screen in particular, which the protocol expresses as a workspace in
    /// no group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(default)]
    pub active: bool,
    #[serde(default)]
    pub urgent: bool,
    /// The protocol's third state: exists, is not shown, is not urgent.
    #[serde(default)]
    pub hidden: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutputConfigure {
    pub name: String,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<ModeRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scale: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transform: Option<Transform>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adaptive_sync: Option<bool>,
    /// Per-head variable-refresh policy. Supersedes `adaptive_sync` when both
    /// are present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vrr: Option<crate::event::VrrMode>,
    /// Source output name. An empty string detaches this head from its source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mirror: Option<String>,

    /// Position in the output layout. Applied after the mode commit succeeds,
    /// and each axis independently — sending only `x` keeps the current `y`
    /// (`src/ipc.c:1150`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y: Option<i32>,
}

/// A requested mode. The compositor prefers an exact modeline the display
/// advertised and falls back to a custom mode, so unusual panels stay
/// configurable (`src/ipc.c:1095`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModeRequest {
    #[serde(default)]
    pub width: i32,
    #[serde(default)]
    pub height: i32,
    /// Zero means "any refresh at this size".
    #[serde(default)]
    pub refresh: i32,
}

/// How many notches one wheel-turn message may name, on one axis.
///
/// A physical wheel reports a handful of detents per event — one for an
/// ordinary click, a few at most for a fast flick or a free-spinning wheel —
/// and a script driving the desktop through `input.scroll` names at most a
/// pageful at a time. Two hundred and fifty-five is a hundred ordinary detents
/// of headroom while staying a byte-sized count: `255` notches is `3825`
/// units of axis distance and `30600` of v120, so neither multiplication
/// saturates on the way to the client. An `i32` of notches is `3.2e10` units
/// and a v120 that has already wrapped to `i32::MAX` — a scroll no hand
/// produced, handed whole to the focused window or to a tray item. The
/// fields below are clamped to this at parse time, so every caller — socket,
/// `viewport msg`, the shell page — is bounded in one place.
pub const MAX_WHEEL_NOTCHES: i32 = 255;

/// How many workspaces one `workspace.list` may carry.
///
/// The shell sends a handful; a desk with a workspace per project on two
/// monitors is still two of them. The bound is what keeps a broken or hostile
/// sender from making the compositor build, relay and log a list of any size
/// it likes — the same shape of bound the framing layer puts on a message.
pub const MAX_WORKSPACES: usize = 512;

/// How many rectangles one `shell.overlay` may carry.
///
/// The list is hit-tested twice per pointer motion and drawn every frame, so
/// its length is a cost the compositor pays for as long as the message stands.
/// The shell sends a handful — one per floating notification and chooser; the
/// bound is what keeps a broken or hostile sender parking thirty thousand
/// rectangles on every mouse move. It matches the compositor's own
/// `MAX_SHELL_OVERLAYS` on the storage side, so a list either side refuses is
/// refused the same way: a parse error against `shell.overlay`.
pub const MAX_OVERLAY_RECTS: usize = 4096;

/// Deserialize a JSON sequence of at most `MAX` items, rejecting oversized
/// payloads before the whole sequence is allocated.
fn bounded_seq<'de, D, T, const MAX: usize>(
    deserializer: D,
    noun: &'static str,
) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct Bounded<T, const MAX: usize>(&'static str, std::marker::PhantomData<T>);
    impl<'de, T: Deserialize<'de>, const MAX: usize> serde::de::Visitor<'de> for Bounded<T, MAX> {
        type Value = Vec<T>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "at most {MAX} {}", self.0)
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> Result<Self::Value, A::Error> {
            let mut out = Vec::new();
            while let Some(item) = seq.next_element::<T>()? {
                if out.len() == MAX {
                    return Err(<A::Error as serde::de::Error>::custom(format!(
                        "more than {MAX} {}",
                        self.0
                    )));
                }
                out.push(item);
            }
            Ok(out)
        }
    }
    deserializer.deserialize_seq(Bounded::<T, MAX>(noun, std::marker::PhantomData))
}

/// Deserialize `shell.overlay`'s rectangles, bounded — the same shape as
/// [`workspaces`].
fn overlay_rects<'de, D>(deserializer: D) -> Result<Vec<OverlayRect>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    bounded_seq::<D, OverlayRect, MAX_OVERLAY_RECTS>(deserializer, "rectangles")
}

/// Deserialize `workspace.list`'s list, bounded.
///
/// Counted as it is built rather than checked afterwards, so a message
/// claiming a million workspaces is cut off at [`MAX_WORKSPACES`] instead of
/// being parsed whole before anyone looks at it. Over the cap is a parse
/// error, which comes back to the sender as an `error` against
/// `workspace.list` — the same answer any other bad body earns.
/// How many gesture capture specs one `gesture.capture` may carry.
pub const MAX_GESTURE_CAPTURES: usize = 64;

/// How many arguments one `shell.command` may carry.
pub const MAX_SHELL_COMMAND_ARGS: usize = 256;

/// How many layout extensions one `config.layout_extensions` may carry.
pub const MAX_LAYOUT_EXTENSIONS: usize = 256;

/// How many extension names one `config.extensions` enable/disable list may carry.
pub const MAX_EXTENSION_NAMES: usize = 256;

/// The largest retained config `Value` payload, in serialised bytes.
///
/// `config.theme`, `config.rules`, `config.layer_rules`, `config.workspaces`
/// and `config.wallpaper_options` are kept whole in the compositor's `Config`,
/// deep-cloned and re-broadcast on every `notify_config`, and written whole
/// to `settings.json` by `config.save`. The lists this crate already bounds
/// (`workspace.list`, `shell.overlay`, `gesture.capture`, ...) cap their
/// *count* before allocating; a `Value` has no count to cap, so it is capped
/// here by serialised size and nesting depth instead. Legitimate payloads are
/// orders of magnitude smaller — the shipped example's rules, layer rules and
/// workspaces together are under a kilobyte — while the framing layer's
/// 1 MiB ceiling is exactly what a hostile or broken sender would otherwise
/// get retained, cloned and re-sent forever.
pub const MAX_CONFIG_VALUE_BYTES: usize = 256 * 1024;

/// The deepest nesting a retained config `Value` may have.
///
/// `serde_json`'s own recursion limit (128) is a stack guard, not a shape
/// policy: values nested a hundred deep parse, are cloned recursively, and
/// round-trip through `to_value`/`from_value` in the apply path. No
/// legitimate theme, rule set, workspace map or wallpaper option nests past
/// single digits.
pub const MAX_CONFIG_VALUE_DEPTH: usize = 32;

/// Measure a parsed `Value` against [`MAX_CONFIG_VALUE_BYTES`] and
/// [`MAX_CONFIG_VALUE_DEPTH`], returning the refusal the deserializer reports.
///
/// Byte cost is the serialised length — the same bytes `notify_config`
/// re-broadcasts and `config.save` persists. Asking `serde_json` to serialise
/// twice (once to measure, once to send) is cheaper than retaining the peer's
/// say-so, and this runs only at parse time, once per setter message.
pub fn config_value_error(value: &serde_json::Value) -> Option<String> {
    // Depth first: it is the recursive walk, and a value nested past the cap
    // fails there without paying for a serialisation of something already
    // refused. The walk is iterative, so measuring an over-deep value cannot
    // overflow the stack it is protecting.
    #[derive(Debug)]
    struct Frame<'a>(&'a serde_json::Value, usize);
    let mut stack = vec![Frame(value, 0)];
    while let Some(Frame(current, depth)) = stack.pop() {
        if depth > MAX_CONFIG_VALUE_DEPTH {
            return Some(format!(
                "config value nested deeper than {MAX_CONFIG_VALUE_DEPTH} levels"
            ));
        }
        match current {
            serde_json::Value::Array(items) => {
                for item in items {
                    stack.push(Frame(item, depth + 1));
                }
            }
            serde_json::Value::Object(fields) => {
                for field in fields.values() {
                    stack.push(Frame(field, depth + 1));
                }
            }
            _ => {}
        }
    }
    match serde_json::to_string(value) {
        Ok(serialised) if serialised.len() > MAX_CONFIG_VALUE_BYTES => Some(format!(
            "config value is {} bytes; maximum is {MAX_CONFIG_VALUE_BYTES} bytes",
            serialised.len()
        )),
        Ok(_) => None,
        Err(error) => Some(format!("config value cannot be serialised: {error}")),
    }
}

/// Deserialize an optional config `Value`, refusing one over
/// [`config_value_error`]'s bounds. Absent is handled by `#[serde(default)]`;
/// an explicit `null` stays `None`, as `Option<Value>` read it before.
fn bounded_value_opt<'de, D>(deserializer: D) -> Result<Option<serde_json::Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct BoundedValue;
    impl<'de> serde::de::Visitor<'de> for BoundedValue {
        type Value = Option<serde_json::Value>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(
                f,
                "null or a config value of at most {MAX_CONFIG_VALUE_BYTES} bytes nested at most {MAX_CONFIG_VALUE_DEPTH} deep"
            )
        }
        fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_some<D2: serde::Deserializer<'de>>(
            self,
            deserializer: D2,
        ) -> Result<Self::Value, D2::Error> {
            let value = serde_json::Value::deserialize(deserializer)?;
            match config_value_error(&value) {
                Some(message) => Err(<D2::Error as serde::de::Error>::custom(message)),
                None => Ok(Some(value)),
            }
        }
    }
    deserializer.deserialize_option(BoundedValue)
}

/// Deserialize an optional identifier where an explicit JSON `null` is refused
/// rather than treated as absent (absent is handled by `#[serde(default)]`).
fn id_not_null<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

fn gesture_captures<'de, D>(deserializer: D) -> Result<Vec<GestureCaptureSpec>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    bounded_seq::<D, GestureCaptureSpec, MAX_GESTURE_CAPTURES>(deserializer, "gesture captures")
}

fn shell_command_args<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    bounded_seq::<D, String, MAX_SHELL_COMMAND_ARGS>(deserializer, "arguments")
}

/// Deserialize a bounded optional sequence, refusing an explicit JSON `null`
/// rather than treating it as absent — absent is handled by `#[serde(default)]`,
/// and `null` is not a missing field. The same rule `id_not_null` applies to
/// the forget/reload ids: reading `null` as “leave it alone” would silently
/// swallow a malformed message, and for the whole-list setters the clear is
/// spelled with an empty array, never with `null`.
fn bounded_opt_seq<'de, D, T, const MAX: usize>(
    deserializer: D,
    noun: &'static str,
) -> Result<Option<Vec<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct OptBounded<T, const MAX: usize>(&'static str, std::marker::PhantomData<T>);
    impl<'de, T: Deserialize<'de>, const MAX: usize> serde::de::Visitor<'de> for OptBounded<T, MAX> {
        type Value = Option<Vec<T>>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "at most {MAX} {}", self.0)
        }
        fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Err(<E as serde::de::Error>::custom(format!(
                "explicit null is not absent: omit the {} field or send an array",
                self.0
            )))
        }
        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Err(<E as serde::de::Error>::custom(format!(
                "explicit null is not absent: omit the {} field or send an array",
                self.0
            )))
        }
        fn visit_some<D2: serde::Deserializer<'de>>(
            self,
            deserializer: D2,
        ) -> Result<Self::Value, D2::Error> {
            bounded_seq::<D2, T, MAX>(deserializer, self.0).map(Some)
        }
    }
    deserializer.deserialize_option(OptBounded::<T, MAX>(noun, std::marker::PhantomData))
}

fn layout_extensions_opt<'de, D>(
    deserializer: D,
) -> Result<Option<Vec<crate::event::LayoutExtension>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    bounded_opt_seq::<D, crate::event::LayoutExtension, MAX_LAYOUT_EXTENSIONS>(
        deserializer,
        "layout extensions",
    )
}

fn extension_names_opt<'de, D>(deserializer: D) -> Result<Option<Vec<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    bounded_opt_seq::<D, String, MAX_EXTENSION_NAMES>(deserializer, "extension names")
}

fn workspaces<'de, D>(deserializer: D) -> Result<Vec<Workspace>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    bounded_seq::<D, Workspace, MAX_WORKSPACES>(deserializer, "workspaces")
}

/// A view id, in the range the wire type can hold.
///
/// This used to be C's `(uint32_t)object_int(object, "id", 0)` copied in
/// Rust — a truncating cast — and that is the defect: `4294967297` addressed
/// view 1, so any two ids a multiple of 2^32 apart were the same window. The
/// wire type is a `u32`, so every id the compositor could ever have handed
/// out is in `0..=u32::MAX`; a number outside it cannot name a view, and
/// wrapping it onto one is an alias rather than a shorthand. It is refused
/// as the malformed message it is.
///
/// The old comment here warned that the shell sends -1 for "no view" and
/// must not be made to see a parse error. It no longer sends one: the
/// empty-column and focus-restore paths in `session.js` and `keys.js` check
/// for a real id before sending. A `-1` that does arrive is a client bug,
/// and answering it with "no such id" beats aliasing it onto `u32::MAX`.
fn view_id<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    // Widest signed type first, so a JSON number of any width lands here.
    let raw = i64::deserialize(deserializer)?;
    u32::try_from(raw).map_err(|_| {
        <D::Error as serde::de::Error>::custom(format!("view id {raw} is outside 0..={}", u32::MAX))
    })
}

/// A wheel step count, clamped to [`MAX_WHEEL_NOTCHES`].
///
/// Clamping rather than refusing, here as everywhere a magnitude arrives
/// off the wire: a sender that asks for a scroll no hand could produce gets
/// the largest scroll a hand could, which keeps a loop that computed its
/// way past the bound scrolling in the direction it meant instead of
/// erroring. The same helper serves `input.scroll`'s axes and
/// `tray.scroll`'s delta, so the two wheel messages share one bound.
fn wheel_notches<'de, D>(deserializer: D) -> Result<i32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    // i64 first, so a number wider than i32 lands here rather than failing
    // the parse outright.
    let raw = i64::deserialize(deserializer)?;
    Ok(raw.clamp(i64::from(-MAX_WHEEL_NOTCHES), i64::from(MAX_WHEEL_NOTCHES)) as i32)
}

fn yes() -> bool {
    true
}

fn one() -> f64 {
    1.0
}

#[cfg(test)]
mod tests;
