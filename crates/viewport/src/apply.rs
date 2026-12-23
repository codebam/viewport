// SPDX-License-Identifier: GPL-3.0-or-later
//
// What each IPC message does. Ports the handler bodies in src/ipc.c.
//
// The defining property of this file is how little geometry is in it: the shell
// computed every rectangle, and the compositor's job is to put the surface
// where it was told and otherwise stay out of the way.

mod config;
mod output;
mod view;

use smithay::utils::SERIAL_COUNTER;

use viewport_ipc::{Event, Request};

use crate::session;
use crate::state::ViewportState;
use crate::views::NO_VIEW;

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::OnceLock;

pub use output::from_smithay_transform;
pub(crate) use output::output_configure_matches_live;
pub use view::focus_view;
pub(crate) use view::{
    configure_size, configure_x11_fullscreen, fullscreen_output_geometry, set_toplevel_state,
    set_view_fullscreen, set_view_maximized, set_view_minimized,
};

/// How many bindings the `bind.add` message may grow the list to.
///
/// The defaults and a hand-written keymap are well under this; it exists so a
/// page that only ever adds cannot make every key press walk an unbounded list.
const MAX_RUNTIME_BINDINGS: usize = 1024;

/// Who sent each save generation, so an asynchronous disk failure can be
/// answered to its sender (see [`session::take_failures`]).
///
/// `session::save` returns before the write happens — the write is on the
/// writer thread — so a failure there (ENOSPC, EACCES) was previously
/// invisible to the sender: `save` said Ok, the `msg` barrier read success,
/// and the file still held the previous layout. The generation is the save's
/// name in both places; this map is the sender's. An entry is dropped as soon
/// as its generation's fate is known — the failure is answered, or the write
/// landed, or a later save for the same path replaced the blob before the
/// writer took it — see [`forget_session_save_senders`]. It is therefore
/// bounded by the saves actually in flight, which was not true while only the
/// failure path removed one.
static SESSION_SAVE_SENDERS: OnceLock<Mutex<HashMap<u64, u64>>> = OnceLock::new();

fn session_save_senders() -> &'static Mutex<HashMap<u64, u64>> {
    SESSION_SAVE_SENDERS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Record who sent the save accepted as `generation` (`0` = deduped identical
/// blob: nothing new was submitted, so no sender is recorded — the earlier
/// save's sender is answered for the same bytes).
pub(crate) fn note_session_save_sender(generation: u64, client: u64) {
    if generation == 0 {
        return;
    }
    let mut senders = session_save_senders()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    senders.insert(generation, client);
}

fn session_save_sender(generation: u64) -> Option<u64> {
    session_save_senders()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&generation)
}

/// Forget the senders of saves whose fate is known.
///
/// The map exists only to answer a disk failure to the client that sent the
/// save. A generation that landed, or that a newer save for the same file
/// superseded, has no failure left to answer and nothing to remember; keeping
/// it was an unbounded leak, since success is the ordinary case. Drained with
/// the failures on the event loop's tick and at `session.query`'s flush (see
/// [`report_failed_session_saves`]).
pub(crate) fn forget_session_save_senders(settled: impl IntoIterator<Item = u64>) {
    let mut senders = session_save_senders()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    for generation in settled {
        senders.remove(&generation);
    }
}

/// Answer the senders of the saves whose writes failed: one `error` event
/// per failed save, to the client that sent it (broadcast when the sender
/// was the compositor itself, client 0). Drained on the event loop's tick;
/// the writer thread only records, this only reports.
///
/// Every other generation that settled — written, or superseded by a newer
/// save — is forgotten here too. Answering the failures first is what makes
/// that safe: a failed generation is settled at the same moment it is queued
/// for an answer, so pruning before the report would drop the sender it is
/// owed to.
pub(crate) fn report_failed_session_saves(state: &mut ViewportState) {
    for (generation, _path) in session::take_failures() {
        let Some(client) = session_save_sender(generation) else {
            continue;
        };
        let event = Event::Error {
            context: "session.save".to_owned(),
            message: "the layout could not be written to disk; the previous \
                      layout is kept"
                .to_owned(),
        };
        if client == 0 {
            state.notify(&event);
        } else {
            state.ipc.send_to(client, &event);
        }
    }
    forget_session_save_senders(session::take_settled_generations());
}

/// Whether carrying this request out would move the keyboard.
///
/// The three that set focus outright. Everything else either does not touch the
/// seat or does so as a consequence of a window appearing, which the lock
/// screen's own surface is drawn over anyway.
fn moves_focus(request: &Request) -> bool {
    matches!(
        request,
        Request::ViewFocus { .. }
            | Request::BackgroundFocus
            | Request::ShellFocus
            | Request::ShellOverview { .. }
    )
}

/// Whether carrying this request out would *act* — on the host, as the user,
/// or on the session itself.
///
/// Moving the keyboard is one way to act on a locked session and not the only
/// one. `shell.exec` runs a line on the host; the four `input.*` requests
/// drive the seat as though a hand had — keys, buttons, motion and the wheel —
/// which behind a lock screen means into whatever box the locker drew;
/// `bind.add` installs a chord that the key path will refuse while locked but
/// that survives past the unlock; and quitting takes the lock screen down with
/// the compositor — a frozen session is logind's to recover, not the socket's.
///
/// Closing a window, reconfiguring a monitor and firing a tray or notification
/// action are the same family reached from the other end. A shell replaying a
/// click it queued before the lock, or a panel left a beat behind, could take
/// the focused window away, move a head to another mode, or run what a tray
/// item or a notification's button does on the host — while the user is
/// looking at a lock screen and believes none of it can happen.
///
/// Pasting from the clipboard history and forgetting entries are in the same
/// family, though they move no window: a paste offers a remembered text as
/// the selection — announced to Xwayland and to a remote desktop session
/// behind the lock — and a forget destroys history nobody unlocked the
/// session to touch. The lock screen's own password box is the shell page's
/// DOM, not a selection paste, so neither is owed a path in.
///
/// `power.action`'s suspend, reboot and poweroff are deliberately *not* here,
/// though they end the session further than `quit` does. A lock screen must
/// offer the user those: the machine is theirs to walk away from or switch
/// off, and a locker that traps them on it is worse than one that lets a
/// trusted sender reach logind — the same authority the lid switch uses, and
/// the same three actions it takes. Quitting is refused not because ending
/// the session is forbidden but because this compositor owns its own
/// lifetime: pulling it down takes the lock screen with it and leaves the
/// machine unlocked and half-dead, which is exactly what the lock is for.
fn acts_while_locked(request: &Request) -> bool {
    matches!(
        request,
        Request::ShellExec { .. }
            | Request::InputKey { .. }
            | Request::InputButton { .. }
            | Request::InputPointer { .. }
            | Request::InputScroll { .. }
            | Request::BindAdd { .. }
            | Request::AiLogin { .. }
            | Request::LauncherLaunch { .. }
            | Request::Quit
            | Request::ViewClose { .. }
            | Request::OutputConfigure(_)
            | Request::TrayActivate { .. }
            | Request::TrayMenuClick { .. }
            | Request::TrayMenuKey { .. }
            | Request::NotificationAction { .. }
            | Request::ExtensionsReload { .. }
            | Request::ConfigExtensions { .. }
            | Request::ClipboardPaste { .. }
            | Request::ClipboardForget { .. }
    )
}

/// The request the locked gate refused only because it drives the seat.
///
/// Those used to be dropped with nothing but a log line while every other
/// refused request was either answered or was a shell bookkeeping message; a
/// script or the MCP bridge got a barrier success for a key that never moved.
/// Naming the wire message here lets `apply` answer the sender with a real
/// `error` while leaving the wider refusal set alone.
fn locked_input_context(request: &Request) -> Option<&'static str> {
    match request {
        Request::InputKey { .. } => Some("input.key"),
        Request::InputButton { .. } => Some("input.button"),
        Request::InputPointer { .. } => Some("input.pointer"),
        Request::InputScroll { .. } => Some("input.scroll"),
        _ => None,
    }
}

/// Whether carrying this request out only asks for state, changing nothing.
///
/// The control socket is shared by the shell, by scripts and — through a
/// page's own code — by whatever that page can reach. A query is safe to
/// answer for any same-user client. Everything else acts on the session, the
/// desktop or the host, and is held to the sender check in `apply`.
///
/// `OskKey` is deliberately absent from `acts_while_locked`: the built-in
/// lock screen has its own on-screen keyboard, and that is the only synthetic
/// key allowed to reach the password field while locked. `apply` gates it on
/// the sender being a supervised shell connection (or client zero, the
/// in-process page) and on the shell-owned lock screen actually drawing;
/// every other sender — `viewport msg`, the MCP bridge, any trusted script —
/// is refused with an `osk.key` error. The lock-screen keyboard still types
/// through this path, which is why it cannot simply be in `acts_while_locked`.
fn reads_only(request: &Request) -> bool {
    // `SessionQuery` looks like a read but is not one: while locked it
    // withdraws the lock screen state and asks the page to draw the lock
    // again, so an untrusted caller could make that happen in a loop. It is
    // privileged like the rest of the session messages; the shell and the
    // CLI are trusted.
    //
    // Every one of these is answered to the client that asked
    // (`ViewportState::answer`); the broadcast paths are for state that
    // changed, not for questions, so no same-user client can make the
    // compositor replay the config, the window list or a history to the
    // shell by asking in a loop.
    //
    // `OutputQuery` is a read because it answers the asker alone
    // (`answer_output_layout`); the reconcile-and-broadcast path is for a
    // layout that changed, not a question about it. A script the compositor
    // did not start — a screenshot helper asking which output to freeze —
    // is exactly who this is for.
    matches!(
        request,
        Request::ViewQuery { .. }
            | Request::ClipboardQuery
            | Request::NotificationList
            | Request::OutputQuery
            | Request::ExtensionsQuery
            | Request::SessionLockQuery
    )
}

/// The full mapped window list for a `view.query` snapshot, built for the
/// asker's trust scope: trusted clients get the placed `rect` and verified
/// `pid` on each `view.added`, untrusted ones get exactly the older shape.
fn snapshot_views(state: &ViewportState, trusted: bool) -> Vec<viewport_ipc::event::ViewAdded> {
    let fallback = state.output_for_new_view();
    state
        .views
        .iter()
        .filter(|view| view.mapped)
        .map(|view| {
            let output = state
                .space
                .outputs_for_element(&view.window)
                .first()
                .map(|output| output.name())
                .unwrap_or_else(|| fallback.clone());
            view.added_with(
                output,
                true,
                state.views.parent_id_of(view),
                state.views.ancestor_ids_of(view),
                trusted,
            )
        })
        .collect()
}

/// Whether a `view.visible true` maps the window back into the `Space`.
///
/// The three facts are the ones the arm used to check inline, with one
/// missing: `view.minimized` takes a window out of the `Space`, and the shell
/// sends `visible true` for every window of the desk it switches to — the
/// minimized ones included — so mapping on `placed && mapped` alone put a
/// window the person had put away back on screen, hit-testable and stacked over
/// the focused one. `view_layout` refuses the same combination for the same
/// reason. A minimized window's `visible` is still recorded by the caller: the
/// layout that follows an un-minimize maps it.
///
/// A free function so the rule can be tested without a `ViewportState`, which
/// owns a `Display`, a `LoopHandle` and a live `Space`.
fn visible_maps_into_space(placed: bool, mapped: bool, minimized: bool) -> bool {
    placed && mapped && !minimized
}

pub fn apply(state: &mut ViewportState, request: Request) {
    // Who is allowed to ask for what, before anything in here is allowed to
    // touch the session.
    //
    // The shell runs with the same user id as the compositor — it has to, to
    // write the config — so uid alone cannot tell a page that escaped its
    // browser from the desktop. Only connections the compositor itself
    // started are trusted; client zero is an in-process apply (the config
    // file, the watchdog) and is the compositor. Everyone else may ask
    // questions, and no one else may act.
    if state.dispatch_client != 0
        && !reads_only(&request)
        && !state.client_is_trusted(state.dispatch_client)
    {
        tracing::warn!(
            "refusing a privileged request from untrusted client {}",
            state.dispatch_client
        );
        reject(
            state,
            "ipc",
            "this client is not allowed to send that request",
        );
        return;
    }

    // Everything except another layout pays off what the last run of layouts
    // left owing, first.
    //
    // `view.layout` is the only thing that defers work — see the end of
    // `view_layout` — and messages are handled one at a time, so a request that
    // reads the stack (`input.pointer` hit-tests against it, `view.list`
    // reports it) is the only way anything inside this dispatch could see it
    // stale. Flushing here rules that out while still letting a run of layouts,
    // which is what an animation frame is, coalesce into one restack.
    if !matches!(request, Request::ViewLayout(_)) {
        state.settle();
    }

    // Nothing moves the keyboard while the session is locked.
    //
    // The key path already refuses to run a binding then (`input.rs`), for the
    // reason that a chord which spawned a terminal would put one on top of the
    // lock screen. This is the same rule for the same reason, and the theft is
    // worse here: focus taken off the lock screen is the password being typed
    // into whatever took it, and every one of these requests is a line on a
    // socket the shell is not the only thing that can reach.
    if state.locked && moves_focus(&request) {
        tracing::debug!("ignoring {request:?} while the session is locked");
        return;
    }
    // The same rule where the stakes are not the keyboard but anything at all:
    // these do not need the focus to matter.
    if state.locked && acts_while_locked(&request) {
        tracing::warn!("refusing {request:?} while the session is locked");
        if let Some(context) = locked_input_context(&request) {
            reject(
                state,
                context,
                "the session is locked; synthetic input is refused while the lock screen is up",
            );
        }
        return;
    }
    // The one synthetic-key exception: the built-in lock screen's own
    // on-screen keyboard is driven by the supervised shell connection (or the
    // in-process page), and a desk with no keyboard needs it to type the
    // password. Anything else — the MCP bridge, `viewport msg`, a script —
    // must not be able to reach that password field while locked, so it gets
    // a structured error instead of an injected key.
    if state.locked && matches!(request, Request::OskKey { .. }) {
        let client = state.dispatch_client;
        let from_shell = client == 0 || state.shell_for_client(client).is_some();
        if !from_shell || !state.lock_owned_by_shell || !state.lock_screen_is_drawing() {
            tracing::warn!("refusing osk.key while the session is locked");
            reject(
                state,
                "osk.key",
                "the session is locked; synthetic keys are refused while the lock screen is up",
            );
            return;
        }
    }

    match request {
        Request::ViewLayout(layout) => {
            view::view_layout(state, layout);
            // A layout can un-hide a window (view_layout sets visible true),
            // which changes whether its idle inhibitor counts.
            if !state.idle_inhibitors.is_empty() {
                state.refresh_idle_inhibit();
            }
        }

        Request::ViewVisible { id, visible } => {
            let Some(view) = state.views.get_mut(id) else {
                return;
            };
            view.visible = visible;
            // Visibility is in the auto-HDR filter too: a hidden window
            // cannot be the fullscreen HDR one, and a shown one may be.
            state.auto_hdr_pending = true;
            let window = view.window.clone();
            let placed = view.placed;
            let mapped = view.mapped;
            let minimized = view.minimized;
            if visible {
                // A minimized window stays out of the Space. `view.minimized`
                // took it out, and mapping it back here — the shell sends
                // `visible true` for every window of the desk it switches to,
                // minimized ones included — rendered it again and made it
                // hit-testable, stacked over the focused window, while the
                // person believed it was put away. `view_layout` refuses the
                // same combination for the same reason. `visible` is still
                // recorded, so the layout that follows an un-minimize maps it.
                if visible_maps_into_space(placed, mapped, minimized) {
                    let location = (view.box_.x, view.box_.y);
                    state.space.map_element(window, location, false);
                    // Mapping stacks on top, which is wrong for a tiled window
                    // coming back to a desktop that has a float over it.
                    state.restack();
                    // The renderer draws from the space and no client commits
                    // for being shown again: the exact mirror of the unmap
                    // below, and needing the same mark or the reopened
                    // window stays invisible until something else redraws.
                    state.needs_render = true;
                    // And the pointer's focus, as the hide arm recomputes it:
                    // a window shown back under a stationary cursor gets the
                    // enter rather than waiting for motion to notice it.
                    let _ = state.refresh_pointer_focus();
                }
            } else {
                state.space.unmap_elem(&window);
                // The renderer draws from the space, and nothing else in this
                // arm changes a pixel: without marking it, the closed
                // window's last frame stayed on screen until something else
                // happened to cause a redraw.
                state.needs_render = true;
                // A window off the desk cannot hold the pointer. The page
                // hides windows before it says where the keyboard goes — a
                // workspace switch is the list going out before the focus
                // comes back in — so the capture is released here, on the
                // window, and not left to a focus change that may come a
                // frame later or never.
                state.release_capture_of(id);
                // And the pointer's focus is recomputed: what it was on is
                // gone from the space, so the leave is owed whether or not
                // the window held a capture.
                let _ = state.refresh_pointer_focus();
            }
            // Hiding or showing a window changes whether an idle inhibitor on
            // it holds (docs/protocols.md § Idle).
            if !state.idle_inhibitors.is_empty() {
                state.refresh_idle_inhibit();
            }
        }

        Request::ViewFullscreen { id, fullscreen } => {
            set_view_fullscreen(state, id, fullscreen);
        }

        Request::ViewMaximized { id, maximized } => {
            set_view_maximized(state, id, maximized);
        }

        Request::ViewMinimized { id, minimized } => {
            set_view_minimized(state, id, minimized);
            if !state.idle_inhibitors.is_empty() {
                state.refresh_idle_inhibit();
            }
        }

        Request::ViewFocus { id } => focus_view(state, id),

        Request::ViewClose { id } => {
            if let Some(view) = state.views.get(id) {
                view.request_close();
            }
        }

        Request::ViewOpacity { id, opacity } => {
            if let Some(view) = state.views.get_mut(id) {
                let opacity = if opacity.is_finite() {
                    opacity.clamp(0.0, 1.0) as f32
                } else {
                    1.0
                };
                if view.opacity != opacity {
                    view.opacity = opacity;
                    // A fade to zero is a debt: the shell must raise it again.
                    // If it never does, the window is a see-through hole with
                    // its frame around it — see `settle_see_through_views`.
                    if opacity <= 0.001 {
                        state.see_through_pending = true;
                    }
                    // The drawn alpha of the window changes and nothing
                    // commits with it — no client knows its window faded — so
                    // this is the only mark the change gets. Without it the
                    // fade lands whenever something else next draws.
                    state.needs_render = true;
                }
            }
        }

        Request::ViewOpacityRule { id, opacity } => {
            if let Some(view) = state.views.get_mut(id) {
                let opacity = if opacity.is_finite() && opacity >= 0.0 {
                    opacity.min(f64::from(f32::MAX)) as f32
                } else if opacity.is_finite() {
                    0.0
                } else {
                    1.0
                };
                if view.rule_opacity != opacity {
                    view.rule_opacity = opacity;
                    state.needs_render = true;
                }
            }
        }

        Request::ViewCapture { id, capture } => {
            let Some(view) = state.views.get_mut(id) else {
                return;
            };
            tracing::debug!("view {id}: capture policy set to {capture}");
            // An explicit answer, so identity changes stop re-deriving the
            // conservative default over the top of it. See `capture_resolved`.
            view.capture_resolved = true;
            if view.capture_allowed != capture {
                view.capture_allowed = capture;
                // Capture is serviced from a render pass. Wake an idle backend
                // so the changed policy reaches any frame waiting on it.
                state.needs_render = true;
            }
        }

        Request::ViewTearing { id, tearing } => {
            if let Some(view) = state.views.get_mut(id) {
                view.rule_tearing = tearing;
            }
        }

        Request::ViewBlur { id, blur } => {
            if let Some(view) = state.views.get_mut(id) {
                if view.rule_blur != blur {
                    view.rule_blur = blur;
                    // Unlike tearing, blur changes what the frame is made of:
                    // the effect element behind the surface appears or goes,
                    // and no client commits with that change — the client never
                    // asked. This is the same mark a rule opacity change gets.
                    state.needs_render = true;
                }
            }
        }

        Request::ViewIdleInhibit { id, inhibit } => {
            let Some(view) = state.views.get_mut(id) else {
                return;
            };
            if view.rule_idle_inhibit != inhibit {
                view.rule_idle_inhibit = inhibit;
                // The inhibitor list is what the idle timer reads, so it has
                // to be recomputed the moment a rule changes it.
                state.refresh_idle_inhibit();
            }
        }

        Request::ViewConfinePointer { id, confine } => {
            if let Some(view) = state.views.get_mut(id) {
                view.rule_confine_pointer = confine;
            }
        }

        Request::ViewAnrResolve { id, action } => {
            state.anr_resolve(id, &action);
        }

        Request::ViewDecorations { id, decorate } => {
            let changed = match state.views.get_mut(id) {
                Some(view) if view.rule_decorate != decorate => {
                    view.rule_decorate = decorate;
                    true
                }
                _ => false,
            };
            if changed {
                // The client must be told the moment the rule moves, not at
                // the next new_decoration.
                state.refresh_decoration(id);
            }
        }

        Request::ViewQuery { since } => {
            // Answered to the client that asked, on its own connection: a
            // read-only query from any same-user script used to broadcast the
            // config, the extensions list, every window and the replays below
            // to the shell and every subscriber, at whatever rate the script
            // chose. See `ViewportState::answer`.
            let client = state.dispatch_client;
            // The trusted-only addressing fields (`rect`, `pid`) and the
            // snapshot scope both follow the existing control-socket trust
            // classification, never anything the client says.
            let trusted = state.client_is_trusted(client);
            let windows = snapshot_views(state, trusted);
            let delta = state.views.snapshot(trusted, since, windows);
            // A delta (`since` named this scope's snapshot) carries only the
            // window events; the config and its companions go with a full
            // snapshot, including the fallback when `since` is unknown, expired
            // or from another scope.
            if delta.full {
                let config = state.config_event();
                state.answer(client, &config);
                let extensions = Event::ExtensionsList {
                    extensions: state.shell_extensions.clone(),
                };
                state.answer(client, &extensions);
                state.answer(
                    client,
                    &Event::ScreencastActive {
                        active: !state.casts.is_empty(),
                    },
                );
            }
            for view in &delta.views {
                state.answer(client, &Event::ViewAdded(view.clone()));
                if state
                    .views
                    .get(view.id)
                    .is_some_and(|v| v.wants_fullscreen())
                {
                    let event = crate::handlers::window_state_command("fullscreen", view.id, true);
                    state.answer(client, &event);
                }
            }
            for id in &delta.removed {
                state.answer(client, &Event::ViewRemoved { id: *id });
            }
            // The terminator: no more window events belong to this snapshot,
            // even when zero windows are mapped. `focused` is the focused view
            // id at snapshot time (`0` = shell) so every snapshot carries it
            // without waiting for a separate `view.focused`.
            let complete = Event::SnapshotComplete(viewport_ipc::event::SnapshotComplete {
                seq: delta.seq,
                focused: state.focused,
                full: delta.full,
            });
            state.answer(client, &complete);
            if delta.full {
                // The page that asked may not be the one the dialogs went to:
                // a reload or a restarted shell process starts with no
                // knowledge of a window that was flagged before it. The flag
                // is the compositor's, so it replays it with the rest of the
                // state — on the asker's connection alone for a socket client.
                if client == 0 {
                    state.replay_anr();
                } else {
                    state.replay_anr_to(client);
                }
                // AI usage is private: an untrusted asker is not answered with
                // it, and a trusted one gets the replay on its own connection.
                if trusted {
                    state.ai_usage.replay_to(client);
                }
            }
        }

        Request::BackgroundFocus => {
            state.toggle_background_focus();
        }

        Request::ShellFocus => {
            // With the engine in this process the shell has no surface, so
            // this can only drop client focus and let the key path forward to
            // WebKit. Out of process it is a surface like any other, and
            // focusing it is what makes the keys arrive.
            let target = state.shell_client_surface().cloned().map(Into::into);
            if let Some(keyboard) = state.seat.get_keyboard() {
                let serial = SERIAL_COUNTER.next_serial();
                keyboard.set_focus(state, target, serial);
            }
            // Keys stopping at the shell is only half of it, and the other
            // half — no window still drawn as the focused one — is what
            // `notify_focus` does with `NO_VIEW`.
            //
            // An empty workspace focuses the shell rather than a window, so a
            // switch that landed here has no centre to warp to: drop the owed
            // warp instead of leaving it for the next window focus to inherit.
            state.pending_workspace_warp = false;
            state.notify_focus(NO_VIEW);
        }

        Request::ScreencastRect {
            x,
            y,
            width,
            height,
        } => {
            // The older, single-rectangle form of `shell.overlay`. A zero size
            // is the shell saying there is nothing above the windows now.
            let origin = state.dispatch_origin;
            // Saturating, as every translation of a wire coordinate below:
            // serde accepts up to i32::MAX, an origin for a second monitor
            // is real pixels, and the sum of the two overflowing is a window
            // on the wrong screen — the very fault the origin exists to
            // prevent — or a panic, depending on the build.
            let (x, y) = (x.saturating_add(origin.x), y.saturating_add(origin.y));
            // And bounded, as every rectangle the layout keeps is: the frame
            // build subtracts the output's origin from this one in `i32`
            // (`render_frame`'s overlay translation), and a rectangle the
            // wire allows at `i32::MIN` against a monitor at a positive
            // origin is a subtraction that panics in a debug build and wraps
            // in a release one. `output.configure` already keeps every
            // monitor inside this bound, so the same bound on what floats
            // above them makes the arithmetic safe by construction rather
            // than by hoping the shell never miscounts.
            let rects = if crate::output_management::layout_rect_ok(x, y, width, height) {
                vec![smithay::utils::Rectangle::new(
                    (x, y).into(),
                    (width, height).into(),
                )]
            } else {
                Default::default()
            };
            // The chooser is a dialog: it is there to be clicked, and it is
            // drawn over whatever it is asking about — so it blurs that too.
            // It takes the keyboard on a press like any other overlay, so the
            // keep-focus list has nothing to carry here.
            state.set_shell_overlays(rects.clone(), rects.clone(), rects, Vec::new());
        }

        Request::ShellOverlay { rects } => {
            // The sender's page coordinates, as in `view_layout`: these are
            // rectangles of the shell's own document, and the compositor holds
            // them in the layout's coordinates because it hit-tests the pointer
            // against them.
            let origin = state.dispatch_origin;
            let placed: Vec<_> = rects
                .into_iter()
                // Bounded here, for the same reason `screencast.rect` above
                // is: the frame build subtracts the output's origin from
                // each of these in `i32`, and the wire allows coordinates
                // that turn that subtraction into an overflow. A rectangle
                // outside the accepted layout is dropped exactly as a
                // zero-sized one is — there is no part of it anywhere the
                // compositor could draw or hit-test it.
                .filter(|rect| {
                    crate::output_management::layout_rect_ok(
                        rect.x.saturating_add(origin.x),
                        rect.y.saturating_add(origin.y),
                        rect.width,
                        rect.height,
                    )
                })
                .map(|rect| {
                    (
                        smithay::utils::Rectangle::new(
                            // Saturating, as in `screencast.rect` above.
                            (
                                rect.x.saturating_add(origin.x),
                                rect.y.saturating_add(origin.y),
                            )
                                .into(),
                            (rect.width, rect.height).into(),
                        ),
                        rect.passthrough,
                        rect.blur,
                        rect.keep_focus,
                    )
                })
                .collect();
            // Everything the shell floats is drawn above the windows; only the
            // ones that did not ask to be seen through take the pointer.
            let hits = placed
                .iter()
                .filter(|(_, passthrough, _, _)| !passthrough)
                .map(|(rect, _, _, _)| *rect)
                .collect();
            let blur = placed
                .iter()
                .filter(|(_, _, blur, _)| *blur)
                .map(|(rect, _, _, _)| *rect)
                .collect();
            // And of the ones that take the press, the ones that leave the
            // keyboard's focus alone — see `OverlayRect::keep_focus`. Only
            // those: a press through a `passthrough` rectangle lands on the
            // window behind it, and that window is where the keyboard
            // belongs.
            let keep_focus = placed
                .iter()
                .filter(|(_, passthrough, _, keep_focus)| !passthrough && *keep_focus)
                .map(|(rect, _, _, _)| *rect)
                .collect();
            let all = placed.into_iter().map(|(rect, _, _, _)| rect).collect();
            state.set_shell_overlays(all, hits, blur, keep_focus);
        }

        Request::ShellOverview { active } => {
            let was_overview = std::mem::replace(&mut state.overview, active);
            if active {
                // The desk is a grid of miniatures and every click belongs to
                // the page: a window's pointer capture would keep both, and
                // the window that asked for it is not the one being used.
                state.release_any_capture();
            }
            // Every click belongs to the shell while the overview is up and to
            // the windows again when it is down, and neither transition
            // involves the pointer moving. Same reason as `set_shell_overlays`.
            let _ = state.refresh_pointer_focus();
            if active {
                // To the desktop page where the shell is a client: the overview
                // is drawn by the shell and driven from the keyboard, so keys
                // have to reach it. Clearing the focus outright is right only
                // for the in-process engine, which is not a client and is
                // handed keys by `Action::Web` precisely because the focus is
                // empty.
                if !state.focus_shell_at(None) {
                    if let Some(keyboard) = state.seat.get_keyboard() {
                        let serial = SERIAL_COUNTER.next_serial();
                        keyboard.set_focus(state, None, serial);
                    }
                }
                // The overview owns the keys, so no window is focused while it
                // is up and none should be drawn as though it were.
                state.activate_view(NO_VIEW);
                return;
            }
            if !was_overview {
                // A repeat of `active: false` is not an overview exit and
                // must not touch the layout the desk is showing.
                return;
            }
            // Undo the overview layout for the views it actually laid out.
            //
            // The shell re-sends a normal layout for every visible window on
            // the way out, but a window hidden through the overview
            // (minimized, another tab, a scratchpad) never received one —
            // clearing its stored clip, frame or scale would strip the
            // scrolling-strip clip or floating frame it went in with. Only
            // views whose last layout came from the overview are reset, and
            // the reset marks a frame because the scale change is compositor
            // state no client commits for: an idle desk otherwise keeps the
            // last thumbnail frame until something unrelated draws.
            let mut changed = false;
            for view in state.views.views_mut() {
                if !view.overview_scaled {
                    continue;
                }
                view.overview_scaled = false;
                changed |= view.scale != 1.0 || view.clip.is_some() || view.frame.is_some();
                view.scale = 1.0;
                view.clip = None;
                view.frame = None;
            }
            if changed {
                state.needs_render = true;
            }
        }

        // The display name is what tells this instance's saved layout from
        // another's: a nested compositor of the same user must not write over
        // the desktop's arrangement, nor read it back as its own.
        //
        // A save that was not written is answered with an `error` rather than
        // silence. `msg` sends a no-reply message behind a barrier and reads
        // the barrier's answer as success, so a silent refusal is reported as
        // a save that landed — and the next `session.query` hands back the
        // layout that is still on disk.
        Request::SessionSave { state: saved } => {
            match session::save_with_generation(&state.socket_name, &saved) {
                Ok(generation) => {
                    // Record the sender so an asynchronous disk failure —
                    // known only later, on the writer thread — reaches the
                    // client that sent this save (see
                    // `report_failed_session_saves`). The synchronous
                    // refusals above are answered here, as before.
                    note_session_save_sender(generation, state.dispatch_client);
                }
                Err(reason) => reject(state, "session.save", &reason),
            }
        }

        Request::SessionQuery => {
            // The layout is written on the writer thread, so a save that
            // arrived a moment ago is finished first: the page asking is
            // usually the one replacing a page that saved on its way out, and
            // handing back the arrangement from before that save is a desktop
            // that comes up one edit old.
            session::flush();
            // The flush waited on every save accepted before it — and the
            // event loop was blocked in it, so no new one could arrive while
            // it ran. Their fates are all known here: answer the failures now
            // rather than at the next tick (the asker is owed the layout those
            // saves carry), which also lets the senders of the ones that
            // landed be dropped with them.
            report_failed_session_saves(state);
            let event = Event::SessionRestore {
                state: session::load(&state.socket_name),
            };
            state.notify(&event);

            // A page asking for the saved layout is a page that has just
            // started — a restart after a crash, a reload, the first load of
            // the session. Whatever the last page had drawn is therefore not
            // on screen, and this one has drawn nothing yet.
            //
            // So the lock screen is withdrawn and asked for again, in that
            // order. Withdrawn, because the flag is per lock and not per page
            // and a restart inside one lock would otherwise inherit it — the
            // compositor would draw the new page's first frames, which are the
            // desktop coming up, over a locked session. Asked for again,
            // because the page that was told to lock is gone and the one that
            // replaced it has no idea the session is locked; without this it
            // draws the desktop and waits to be clicked.
            // Ownership, not the configured mode — the same rule
            // `shell_owns_lock` states. An `ext-session-lock-v1` locker can
            // hold a session configured for the built-in screen; telling this
            // shell to draw a lock screen over it made a second, unreachable
            // one, and its `session.unlock` was (correctly) ignored by
            // `try_unlock`.
            if state.locked && state.lock_owned_by_shell {
                state.forget_lock_screen();
                let generation = state.lock_generation;
                let can_authenticate = state.authenticator.online();
                tracing::info!(
                    "lock: telling a page that has just started to draw lock {generation}"
                );
                state.notify(&Event::SessionLock {
                    generation,
                    can_authenticate,
                });
                state.focus_lock_shell();
            }
        }

        // The authoritative read behind `session.lock`/`session.unlock`:
        // answered to the asker alone, from the compositor's own `locked`
        // flag, so a connection that began after the lock started can still
        // find out before it tries to inject anything.
        Request::SessionLockQuery => {
            let locked = state.locked;
            let client = state.dispatch_client;
            state.answer(client, &Event::SessionLockState { locked });
        }

        // The one thing the `lock` binding, the idle deadline and the lid all
        // do. Nothing here decides what locking means; `lock_session` does,
        // once, from the config.
        Request::SessionLock => state.lock_session(),

        Request::SessionLockDrawn { generation } => {
            // The blanket sender check above already turned away every
            // socket the compositor does not trust. Kept explicit as well:
            // this is the one request whose whole meaning is "the lock
            // screen is really mine", and it must still hold if the
            // blanket rule is ever loosened.
            if state.dispatch_client != 0 && !state.client_is_trusted(state.dispatch_client) {
                reject(
                    state,
                    "session.lock.drawn",
                    "this sender may not report the lock screen",
                );
                return;
            }
            state.lock_screen_drawn(generation);
        }

        Request::SessionUnlock {
            generation,
            password,
        } => state.try_unlock(generation, password),

        Request::WorkspaceList { workspaces } => {
            // The shell's list, whole. Publishing it is the compositor's only
            // part in workspaces; see `crate::workspace`.
            tracing::info!(
                "workspaces: {} from the shell{}",
                workspaces.len(),
                workspaces
                    .iter()
                    .map(|w| format!(
                        " [{} {:?}{}{}]",
                        w.id,
                        w.name,
                        w.output
                            .as_deref()
                            .map(|o| format!(" on {o}"))
                            .unwrap_or_default(),
                        if w.active { " active" } else { "" }
                    ))
                    .collect::<String>()
            );
            // A switch is the active set moving, not merely the list changing:
            // a name, an urgency or a new empty workspace leaves the active ids
            // alone. When it moves and the policy wants a warp, owe it to the
            // next focus — the shell publishes this list from inside its
            // relayout, then focuses the first window on the new workspace, so
            // the target is named by the `view.focus` that follows. Mode 2
            // forces the warp past `no_warps`; mode 1 yields to it.
            let active_before = state.workspace_state.active_ids();
            let active_after: std::collections::BTreeSet<String> = workspaces
                .iter()
                .filter(|w| w.active)
                .map(|w| w.id.clone())
                .collect();
            let warp_wanted = state.warp_on_change_workspace == 2
                || (state.warp_on_change_workspace == 1 && !state.no_warps);
            state.pending_workspace_warp = warp_wanted && active_before != active_after;
            let outputs: Vec<_> = state.space.outputs().cloned().collect();
            let dh = state.display_handle.clone();
            state
                .workspace_state
                .set::<ViewportState>(&dh, &outputs, workspaces);
        }
        Request::OutputConfigure(config) => output::output_configure(state, config),

        Request::OutputActive { name } => {
            // An enabled logical head, not merely any head that exists:
            // `active_output` is where a new window opens and which output
            // `OutputInfo::active` names. A mirror sink and a disabled head
            // are real physical heads deliberately absent from the Space, so
            // naming one of them here left `output_infos` reporting no active
            // output at all and `output_for_new_view` falling back to the
            // first mapped head. `output_by_name` is the mapped Space, which
            // holds exactly the enabled desktop heads.
            if state.output_by_name(&name).is_none() {
                reject(state, "output.active", "no such output");
            } else {
                state.active_output = Some(name);
            }
        }

        Request::GestureCapture { gestures } => {
            // Whole replacement, with malformed zero-finger entries and
            // duplicates made harmless. The active sequence stays frozen.
            let mut gestures: Vec<_> = gestures
                .into_iter()
                .filter(|gesture| gesture.fingers > 0)
                .collect();
            gestures.sort_by_key(|gesture| (gesture.kind as u8, gesture.fingers));
            gestures.dedup();
            state.live_gestures = gestures;
        }

        // Straight back out as the event a keybinding produces. No validation:
        // the shell is the only thing that knows its own verbs, and it already
        // warns about the ones it does not recognise.
        Request::ShellCommand { command, args } => {
            state.notify(&viewport_ipc::event::Event::ShellCommand { command, args });
        }

        // Run a shell command on the host — the bridge the bar's widgets use
        // to open things or drive the sink through wpctl. Same spawn path a
        // keybinding's `exec` uses; the shell composes the exact line.
        Request::ShellExec { command } => {
            crate::input::spawn_with_env(&command, &state.child_display_env());
        }

        // Re-sample the status bar now, for anything that changed something it
        // reports and does not want to wait for the next two-second tick.
        Request::StatusRefresh => state.status_tick(),

        Request::StatusVolume {
            target,
            delta,
            mute,
        } => {
            // The node names wpctl knows. Refused rather than passed through:
            // this is a string from a page, and `wpctl` takes an id where it
            // does not recognise a name.
            let node = match target.as_str() {
                "sink" => crate::status::SINK,
                "source" => crate::status::SOURCE,
                other => {
                    reject(state, "status.volume", &format!("no such target {other:?}"));
                    return;
                }
            };

            // Changed and then sampled, in that order, and neither on this
            // thread: the worker runs `wpctl` and measures what it left, and
            // the answer comes back through the status channel, which reports
            // it to the shell the moment the audio state differs. The
            // compositor waiting for two forks per scroll was a stall the
            // scroll wheel could outrun.
            //
            // The reply is true only where there is no worker to ask, and then
            // the change has already been made in line.
            if state.status.set_audio(node, delta, mute) {
                state.status_tick_with_osd(Some(if node == crate::status::SINK {
                    viewport_ipc::event::StatusOsd::Volume
                } else {
                    viewport_ipc::event::StatusOsd::Microphone
                }));
            }
        }

        Request::OutputQuery => state.answer_output_layout(state.dispatch_client),

        // Somebody can see the screen they just changed, so the countdown
        // `output_configure` started can lapse. See
        // `ViewportState::arm_output_revert`.
        Request::OutputConfirm => state.confirm_output_revert(),

        // And the other answer: put it back now rather than in what is left of
        // the twelve seconds. Nothing pending is not a refusal — the deadline
        // may have fired a moment before the click, and the desk is then in
        // exactly the state the click asked for.
        Request::OutputRevert => state.output_revert_tick(),

        Request::OutputHdr { name, enabled } => {
            let name = name
                .or_else(|| state.active_output.clone())
                .unwrap_or_default();
            if state.output_by_name(&name).is_none() {
                reject(state, "output.hdr", "no such output");
                return;
            }
            // Absent toggles, which is what a keybinding wants and what a
            // settings panel does not (`src/ipc.c:1321`).
            let want = enabled.unwrap_or_else(|| !state.hdr_enabled(&name));
            if let Err(e) = state.set_hdr(&name, want) {
                reject(state, "output.hdr", &format!("{e:#}"));
            } else {
                // A switch the user just made is theirs. If automatic HDR had
                // switched this screen and still held the record, leaving the
                // window would undo the user's choice: the release commits
                // SDR against a toggle they made on purpose. The manual
                // switch takes ownership the other way round too — a screen
                // put in HDR by hand is not this code's to give back.
                state.auto_hdr.remove(&name);
            }
        }

        // Both go through the same path a real hotplug takes — map or unmap in
        // the `Space`, then tell the shell — so what the tests exercise is the
        // code a monitor being plugged in runs, not a simulation of it.
        Request::OutputTestAdd => {
            // A virtual monitor can be plugged into a running session on any
            // backend, not only under --headless: the subsystem comes up
            // lazily the first time one is asked for, and its frame timer
            // drives only the virtual outputs beside the real backend's own.
            if let Err(e) = crate::headless::ensure_subsystem(state) {
                reject(state, "output.test_add", &format!("{e:#}"));
                return;
            }
            {
                use crate::output_management::{layout_extent, layout_extent_ok, layout_rect_ok};
                const MAX_VIRTUAL_OUTPUTS: usize = 50;
                let virtuals = state
                    .headless
                    .as_ref()
                    .map(|headless| headless.outputs.len())
                    .unwrap_or(0);
                if virtuals >= MAX_VIRTUAL_OUTPUTS {
                    reject(
                        state,
                        "output.test_add",
                        &format!(
                            "already {virtuals} virtual outputs; refusing to plug in more than {MAX_VIRTUAL_OUTPUTS}"
                        ),
                    );
                    return;
                }
                // The extent `add` would leave: the headless mode, placed
                // where `add` places it — to the right of everything already
                // mapped, at y = 0 — beside every rectangle now in the desk.
                // The mode is the subsystem's own, not whatever an existing
                // virtual head was later configured to, and it is there even
                // before the first virtual head exists.
                let mode_size = state.headless.as_ref().map(|headless| headless.mode().size);
                if let Some(mode_size) = mode_size {
                    let size = crate::output_management::logical_size(
                        mode_size,
                        smithay::utils::Transform::Normal,
                        1.0,
                    )
                    .unwrap_or_default();
                    let x = state
                        .space
                        .outputs()
                        .filter_map(|other| state.space.output_geometry(other))
                        .map(|geometry| geometry.loc.x.saturating_add(geometry.size.w))
                        .max()
                        .unwrap_or(0);
                    // The new head's own rectangle has to be inside the
                    // accepted layout as well as the desk's extent fitting
                    // one frame: a head past the coordinate bound would make
                    // every later pointer and overlay sum overflow.
                    if !layout_rect_ok(x, 0, size.w, size.h) {
                        reject(
                            state,
                            "output.test_add",
                            "the virtual output would lie outside the accepted layout",
                        );
                        return;
                    }
                    let rects = state
                        .space
                        .outputs()
                        .filter_map(|other| state.space.output_geometry(other))
                        .map(|geometry| {
                            (
                                geometry.loc.x,
                                geometry.loc.y,
                                geometry.size.w,
                                geometry.size.h,
                            )
                        })
                        .chain(std::iter::once((x, 0, size.w, size.h)));
                    if layout_extent(rects).is_some_and(|extent| !layout_extent_ok(extent)) {
                        reject(
                            state,
                            "output.test_add",
                            "the layout this virtual output makes is larger than one frame",
                        );
                        return;
                    }
                }
            }
            match crate::headless::add(state) {
                Some(_) => {
                    state.notify_output_layout();
                    state.advertise_outputs();
                }
                None => reject(
                    state,
                    "output.test_add",
                    "could not create the headless output",
                ),
            }
        }
        Request::OutputTestRemove { name } => {
            if crate::headless::remove(state, name.as_deref()) {
                state.notify_output_layout();
                state.advertise_outputs();
            } else {
                reject(
                    state,
                    "output.test_remove",
                    // Two different noes, deliberately not distinguished: a
                    // caller that gets this back cannot act differently on
                    // "wrong backend" than on "no such output".
                    "no such headless output",
                );
            }
        }

        // The shell drew the notification, so the shell is what knows the user
        // pressed a button or dismissed it. All three end the notification;
        // they differ in what the sender is told, and a sender does act on
        // that — one that sees Dismissed knows the user saw it.
        Request::NotificationAction { id, action } => {
            if let Some(action) = action.as_deref() {
                state.notifications.invoke_action(id, action);
            }
            state.notification_ended(id, crate::notification::CloseReason::Dismissed);
            // Acted on is finished with. A message whose button has been
            // pressed — a mail opened, an update started — is not something
            // to go back to later, which is what the centre is for.
            //
            // Dismissing and expiring do not do this, deliberately: both mean
            // the popup went, and the popup going is the reason a centre
            // exists at all.
            if state.notification_history.forget(id) {
                state.publish_notification_history();
            }
        }
        Request::NotificationDismiss { id } => {
            state.notification_ended(id, crate::notification::CloseReason::Dismissed);
        }
        Request::NotificationExpire { id } => {
            state.notification_ended(id, crate::notification::CloseReason::Expired);
        }

        // The centre. Kept by the compositor rather than by the page, because
        // the page is restarted when it crashes and reloaded when its
        // stylesheet changes, and a history that lived there would be lost by
        // both — see `crate::notification::History`.
        Request::NotificationList => {
            state.answer_notification_history(state.dispatch_client);
        }

        Request::NotificationForget { id } => {
            // Forgetting is not closing, so no sender is told: it was already
            // told when the popup went, and being tidied out of a list it
            // cannot see is not an event it has any use for.
            let changed = match id {
                Some(id) => state.notification_history.forget(id),
                None => state.notification_history.clear(),
            };
            if changed {
                state.publish_notification_history();
            }
        }

        // The shell draws the tray, so the shell is what knows which icon was
        // hit and where it sits. Both go straight out to the application that
        // owns the item, on the tray's own thread — an application that has
        // stopped answering the bus must not stall the compositor.
        Request::TrayActivate { id, button, x, y } => match button.as_str() {
            "" | "primary" | "secondary" | "menu" => state.tray.activate(id, button, x, y),
            other => reject(state, "tray.activate", &format!("no such button {other:?}")),
        },
        // The clipboard history: what is in it, putting one back, and
        // forgetting. Everything the compositor already sees — it brokers
        // every selection on the session — so none of this is a second daemon
        // holding a data-control connection open.
        Request::ClipboardQuery => state.answer_clipboard(state.dispatch_client),
        Request::ClipboardPaste { id } => {
            let Some(_text) = state.clipboard.take(id) else {
                // Gone: the history was cleared, or the limit dropped, while
                // the picker was open. Not worth refusing over — the picker is
                // told what the history is now.
                state.notify_clipboard();
                return;
            };
            state.offer_clipboard();
            state.notify_clipboard();
        }
        Request::ClipboardForget { id } => {
            // Everything, which is what somebody asks for after copying a
            // password. A selection a client owns is left alone: taking the
            // clipboard away from the application that owns it is not this
            // compositor's to do. One the compositor owns is taken back with
            // the text, because an offer with nothing behind it answers every
            // paste with silence.
            state.forget_clipboard(id);
            state.notify_clipboard();
        }

        // The launcher: the list, and starting what was chosen. The scan and
        // the token are the state's; this is only the routing, which is what
        // this file is.
        Request::LauncherQuery { filter } => state.launcher_query(filter),
        Request::LauncherLaunch { id, generation } => state.launcher_launch(id, generation),

        // A button on the bar's media widget, sent to whichever player the
        // compositor last reported. The action is checked there rather than
        // here, where the list of methods lives.
        Request::MprisControl { action } => state.mpris.control(action),
        Request::AiLogin { provider } => {
            if provider == "openai" {
                state.ai_usage.login_openai();
            } else {
                reject(
                    state,
                    "ai.login",
                    &format!("no OAuth login for {provider:?}"),
                );
            }
        }
        Request::PowerProfile { profile } => state.power.set_profile(profile),
        // The bar's power picker. Three go to logind through the UPower
        // worker — the call the lid policy makes when a hinge closes, and its
        // two siblings — and the one this compositor owns outright is not in
        // the group: quitting is a `Request::Quit`, and routing it here would
        // leave two ways to do one thing.
        Request::PowerAction { action } => {
            // The refusal reaches the client rather than the log alone: an
            // unknown verb, a second action while one is in flight, and a
            // missing worker are all this client's to hear about — the
            // first two used to be a silent queue (or a silent loss).
            if let Err(refusal) = state.power.act(&action) {
                reject(state, "power.action", &refusal.to_string());
            }
        }

        // The on-screen keyboard, and the only place it touches this file:
        // everything else it needs — the layout to draw, when to show
        // itself — is decided in the shell and in `sync_osk_wanted`. A tap is
        // `pressed: true` immediately followed by `pressed: false`; a key
        // held down is `true` once and `false` on lift, and the seat's own
        // keyboard repeat takes it from there, the same as a hardware key.
        // See `Request::OskKey`'s doc comment for why this is `inject_keysym`
        // and not `commit_string` through the input-method path.
        Request::OskKey { keysym, pressed } => {
            // `inject_keysym` answers whether the active keymap had a key for
            // this symbol. Discarding it turned a non-US layout or an
            // unsupported character into `ok: true` with a silent no-op; the
            // caller gets the refusal instead, against `osk.key`.
            if !state.inject_keysym(keysym, pressed) {
                let name = smithay::input::keyboard::xkb::keysym_get_name(
                    smithay::input::keyboard::Keysym::new(keysym),
                );
                reject(
                    state,
                    "osk.key",
                    &format!(
                        "no key in the active keyboard layout produces keysym {keysym:#x} ({name})"
                    ),
                );
            }
        }

        // The two radios. Everything here is handed straight to the worker
        // that owns the bus connection — the checking is done there, where the
        // list of what NetworkManager and BlueZ will be asked lives, and the
        // compositor's loop never waits for either of them.
        //
        // `network.scan` and `bluetooth.scan` are also how the shell says a
        // picker is open: absent `enabled` means yes, which is what a picker
        // sends when it opens, and `false` is what it sends when it goes away.
        // A page that goes away without sending it — a crash, a reload — is
        // answered by the compositor instead; see `Bluetooth::forget_picker`.
        Request::NetworkScan { enabled } => state.network.watch(enabled.unwrap_or(true)),
        Request::NetworkConnect { ssid, passphrase } => state.network.connect(ssid, passphrase),
        Request::NetworkDisconnect => state.network.disconnect(),
        Request::NetworkRadio { enabled } => state.network.radio(enabled),
        Request::BluetoothPower { enabled } => state.bluetooth.power(enabled),
        Request::BluetoothScan { enabled } => state.bluetooth.watch(enabled.unwrap_or(true)),
        Request::BluetoothDevice { address, action } => state.bluetooth.device(address, action),

        // Both halves of an open menu: a row chosen, and the menu going away
        // without one. The application is told either way, because a menu it
        // is never told about closing is one it believes is still on screen.
        Request::TrayMenuClick { id, item } => state.tray.menu_click(id, item),
        Request::TrayMenuKey { id, key, item } => state.tray.menu_key(id, key, item),
        Request::TrayMenuClosed { id } => state.tray.menu_closed(id),
        Request::TrayScroll {
            id,
            delta,
            orientation,
        } => match orientation.as_str() {
            "" | "vertical" | "horizontal" => state.tray.scroll(id, delta, orientation),
            other => reject(
                state,
                "tray.scroll",
                &format!("no such orientation {other:?}"),
            ),
        },

        Request::BindAdd { chord, action } => {
            // Runtime binds from the shell are additive and expendable; the
            // ones that must survive a broken shell are the defaults.
            //
            // Bounded: every one is walked on every key press, so a page that
            // only ever adds grows both the list and the per-keystroke cost for
            // the life of the session. A chord that replaces an existing one is
            // always allowed — that is how a runtime bind is taken back.
            let replaces =
                crate::binding::parse(&format!("{chord}={action}")).is_some_and(|binding| {
                    state
                        .bindings
                        .iter()
                        .any(|existing| same_chord(existing, &binding))
                });
            if !replaces && state.bindings.len() >= MAX_RUNTIME_BINDINGS {
                reject(state, "bind.add", "too many runtime bindings");
            } else if !install_binding(&mut state.bindings, &chord, &action) {
                reject(state, "bind.add", &format!("{chord}={action}"));
            }
        }

        // Driving the pointer from the socket. The same calls the libinput
        // path makes, in the same order, so a scripted click and a real one
        // are the same event by the time anything sees it.
        Request::InputPointer { x, y } => state.inject_pointer(x, y),

        Request::InputButton { button, pressed } => state.inject_button(button, pressed),

        Request::InputKey { keycode, pressed } => state.inject_key(keycode, pressed),

        Request::InputScroll { dx, dy } => state.inject_scroll(dx, dy),

        request @ (Request::ConfigGaps { .. }
        | Request::ConfigBorder { .. }
        | Request::ConfigWallpaper { .. }
        | Request::ConfigWallpaperOptions { .. }
        | Request::ConfigDarkMode { .. }
        | Request::ConfigGameMode { .. }
        | Request::ConfigCursor { .. }
        | Request::ConfigMotion { .. }
        | Request::ConfigGroup { .. }
        | Request::ConfigClock { .. }
        | Request::ConfigBar { .. }
        | Request::ConfigBarBlur { .. }
        | Request::ConfigBarWidgets { .. }
        | Request::ConfigBarItems { .. }
        | Request::ConfigLogo { .. }
        | Request::ConfigTutorial { .. }
        | Request::ConfigTilingMode { .. }
        | Request::ConfigLayout { .. }
        | Request::ConfigLayoutExtensions { .. }
        | Request::ConfigFocusCrossesOutputs { .. }
        | Request::ConfigOsk { .. }
        | Request::ConfigTray { .. }
        | Request::ConfigClipboardHistory { .. }
        | Request::ConfigIconTheme { .. }
        | Request::ConfigTheme { .. }
        | Request::ConfigRules { .. }
        | Request::ConfigLayerRules { .. }
        | Request::ConfigDecorations { .. }
        | Request::ConfigWorkspaces { .. }
        | Request::ConfigOpacity { .. }
        | Request::ConfigIdle { .. }
        | Request::ConfigLid { .. }
        | Request::ConfigKeyboard { .. }
        | Request::ConfigInput { .. }
        | Request::ConfigNotifications { .. }
        | Request::ConfigMagnify { .. }
        | Request::ConfigSave
        | Request::ExtensionsQuery
        | Request::ExtensionsReload { .. }
        | Request::ConfigExtensions { .. }) => {
            if let Err(unhandled) = config::apply_config(state, request) {
                unreachable!("config request not handled by apply_config: {unhandled:?}");
            }
        }

        Request::Quit => state.shutdown(),
    }
}

/// Report a refusal to the client that earned it.
pub(super) fn reject(state: &mut ViewportState, context: &str, message: &str) {
    let event = Event::Error {
        context: context.to_owned(),
        message: message.to_owned(),
    };
    let client = state.dispatch_client;
    if client == 0 {
        state.notify(&event);
    } else {
        state.ipc.send_to(client, &event);
    }
}

/// Whether two bindings are drawn on the same chord, in the same mode — and
/// so the thing a runtime bind replaces.
///
/// The whole identity, every field of it. A wheel binding and a mouse-button
/// binding both carry keysym 0, because each is drawn on no key at all, so
/// matched on modifiers and keysym alone they are indistinguishable from
/// each other and from every chord those modifiers leave unmapped — which is
/// how registering `Mod4+WheelUp` used to delete `Mod4+WheelDown` and
/// `Mod4+Mouse4` with it. And the mode is part of what a chord *is*: a plain
/// `h` shares its keysym with the resize mode's `h`, and replacing one is
/// not replacing the other. `release` is part of it for the same reason:
/// `release+Mod4+q` is the other half of the key, not another name for the
/// press, and matching on everything but that made registering one replace
/// the other.
///
/// (`binding::shadows` looks close and is not: it asks whether an earlier
/// key binding swallows a later one, which is a question about
/// reachability, not identity.)
fn same_chord(a: &crate::binding::Binding, b: &crate::binding::Binding) -> bool {
    a.mode == b.mode
        && a.modifiers == b.modifiers
        && a.keysym == b.keysym
        && a.button == b.button
        && a.wheel == b.wheel
        && a.locked == b.locked
        && a.release == b.release
        && a.long_press == b.long_press
        && a.click == b.click
        && a.drag == b.drag
        && a.universal == b.universal
        && a.ignore_mods == b.ignore_mods
        && a.device == b.device
}

/// Register a runtime binding from a `bind.add` message.
///
/// Replaced rather than appended when the chord is already taken, so
/// re-registering one does not leave the older binding shadowing it — but
/// only *its own* chord goes, by the full identity [`same_chord`]
/// matches on.
fn install_binding(bindings: &mut Vec<crate::binding::Binding>, chord: &str, action: &str) -> bool {
    match crate::binding::parse(&format!("{chord}={action}")) {
        Some(binding) => {
            bindings.retain(|existing| !same_chord(existing, &binding));
            bindings.push(binding);
            true
        }
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use viewport_ipc::request::OutputConfigure;

    use super::*;

    #[test]
    fn bind_add_replaces_the_same_chord_and_nothing_else() {
        use crate::binding::{Action, Wheel};
        use smithay::input::keyboard::{keysyms, ModifiersState};

        let mut bindings = crate::binding::defaults("foot", Some("wmenu-run"), "tiling");

        // A plain `h` shares its modifiers and its keysym with the resize
        // mode's `h`. Replaced on those two alone, adding the first deleted
        // the second — and resize mode lost half its keymap to a bind that
        // never mentioned it.
        assert!(install_binding(
            &mut bindings,
            "h",
            "shell layout.focus left"
        ));
        let free = ModifiersState::default();
        assert!(
            crate::binding::match_binding(&bindings, &free, keysyms::KEY_h, "resize", false, false)
                .is_some(),
            "the resize-mode binding for h is gone"
        );
        assert!(
            crate::binding::match_binding(&bindings, &free, keysyms::KEY_h, "", false, false)
                .is_some()
        );

        // Wheel and button bindings carry keysym 0, because each is drawn on
        // no key at all. Replaced on the keysym alone, registering one wheel
        // direction deleted the other direction and the side button with it.
        assert!(install_binding(&mut bindings, "Mod4+Mouse4", "close"));
        assert!(install_binding(
            &mut bindings,
            "Mod4+WheelUp",
            "shell workspace.next"
        ));
        assert!(install_binding(
            &mut bindings,
            "Mod4+WheelDown",
            "shell workspace.prev"
        ));
        let held = ModifiersState {
            logo: true,
            ..Default::default()
        };
        assert!(
            crate::binding::match_button(&bindings, &held, 0x113, "", false).is_some(),
            "the Mouse4 binding is gone"
        );
        assert_eq!(
            crate::binding::match_wheel(&bindings, &held, Wheel::Down, "", false),
            Some(&Action::Shell("workspace.prev".to_owned())),
            "the WheelDown binding is gone"
        );

        // And the chord that *was* named is replaced rather than appended
        // to, so re-registering one does not leave the older binding
        // shadowing it.
        let before = bindings.len();
        assert!(install_binding(
            &mut bindings,
            "Mod4+WheelUp",
            "shell workspace.switch 2"
        ));
        assert_eq!(bindings.len(), before);
        assert_eq!(
            crate::binding::match_wheel(&bindings, &held, Wheel::Up, "", false),
            Some(&Action::Shell("workspace.switch 2".to_owned()))
        );

        // Distinct trigger selectors (long_press, click/drag, device, universal,
        // ignore_mods) must coexist rather than overwriting each other.
        let mut distinct = Vec::new();
        assert!(install_binding(&mut distinct, "Mod4+q", "close"));
        assert!(install_binding(
            &mut distinct,
            "long_press+Mod4+q",
            "shell overview"
        ));
        assert!(install_binding(
            &mut distinct,
            "click+Mod4+Mouse1",
            "shell click"
        ));
        assert!(install_binding(
            &mut distinct,
            "drag+Mod4+Mouse1",
            "shell drag"
        ));
        assert!(install_binding(
            &mut distinct,
            "device:KeyboardA+Mod4+q",
            "shell a"
        ));
        assert!(install_binding(
            &mut distinct,
            "device:KeyboardB+Mod4+q",
            "shell b"
        ));
        assert_eq!(distinct.len(), 6);
    }

    /// `release+` is Hyprland's `bindr` and the binding half of the same
    /// feature lives in `binding.rs`; this is the runtime-bind half. A chord
    /// matched on every field but `release` made `Mod4+q` and
    /// `release+Mod4+q` the same binding, so adding the release half silently
    /// deleted the press half (and vice versa).
    #[test]
    fn a_release_binding_does_not_replace_its_press_half() {
        let press = crate::binding::parse("Mod4+q=close").unwrap();
        let release = crate::binding::parse("release+Mod4+q=close").unwrap();
        assert!(
            !same_chord(&press, &release),
            "the two halves of a key must not compare as the same chord"
        );
        assert!(same_chord(&release, &release.clone()));

        let mut bindings = Vec::new();
        assert!(install_binding(&mut bindings, "Mod4+q", "close"));
        assert!(install_binding(
            &mut bindings,
            "release+Mod4+q",
            "shell layout.focus left"
        ));
        assert_eq!(
            bindings.len(),
            2,
            "registering the release half replaced the press half"
        );

        // Re-registering one half replaces that half alone.
        assert!(install_binding(
            &mut bindings,
            "release+Mod4+q",
            "shell layout.focus right"
        ));
        assert_eq!(bindings.len(), 2);
    }

    /// `launcher.launch` acts on the host — the same `spawn_with_env` path
    /// `shell.exec` is refused for — and was missing from
    /// `acts_while_locked`, so behind a lock screen the picker could run a
    /// `.desktop`'s `Exec=` line as the user. Asked of the predicate itself,
    /// so a variant that slips out of the list fails here rather than being
    /// read back out of the source it came from.
    #[test]
    fn launcher_launch_acts_while_locked() {
        assert!(acts_while_locked(&Request::LauncherLaunch {
            id: 1,
            generation: 1
        }));
    }

    /// Pasting a history entry offers it as the selection — announced to
    /// Xwayland and to a remote desktop session — and forgetting destroys
    /// entries. Both were carried out behind the lock screen because the
    /// allow list called them harmless bookkeeping; "at most owns the
    /// selection" is acting on the session. Asked of the predicate itself.
    #[test]
    fn clipboard_paste_and_forget_act_while_locked() {
        assert!(acts_while_locked(&Request::ClipboardPaste { id: 1 }));
        assert!(acts_while_locked(&Request::ClipboardForget { id: None }));
        assert!(acts_while_locked(&Request::ClipboardForget { id: Some(1) }));
    }

    /// `shell.overview` drops the seat keyboard exactly as `shell.focus`
    /// does and was missing from `moves_focus`, so the in-flight keystroke
    /// landed nowhere instead of on the lock screen. Behavioural, for the
    /// same reason as the test above.
    #[test]
    fn shell_overview_moves_focus() {
        assert!(moves_focus(&Request::ShellOverview { active: true }));
    }

    /// The negative space around those two. `view.focus` names a window the
    /// lock screen is drawn over, so it moves the keyboard when unlocked
    /// and is refused when locked — but it never *acts*, and a gate that
    /// treated it as acting would refuse it outright.
    #[test]
    fn view_focus_moves_focus_but_never_acts() {
        let request = Request::ViewFocus { id: 1 };
        assert!(moves_focus(&request));
        assert!(!acts_while_locked(&request));
    }

    /// A query changes nothing and moves nothing, so it is answered for any
    /// same-user client and never hits either gate. `SessionQuery` is the
    /// interesting half: while locked it withdraws the lock screen state and
    /// asks the page to draw again, which is why it is privileged rather
    /// than `reads_only` — but privileged is not the same as gated.
    #[test]
    fn queries_neither_move_focus_nor_act() {
        assert!(!moves_focus(&Request::ViewQuery { since: None }));
        assert!(!acts_while_locked(&Request::ViewQuery { since: None }));
        assert!(!moves_focus(&Request::SessionQuery));
        assert!(!acts_while_locked(&Request::SessionQuery));
        // The output layout is a read like the view list: answered to the
        // asker alone, reconciling nothing, so any same-user script may ask.
        assert!(reads_only(&Request::OutputQuery));
        assert!(!moves_focus(&Request::OutputQuery));
        assert!(!acts_while_locked(&Request::OutputQuery));
        // Lock state is a read too: it names what the screen is already
        // showing and is answered to the asker alone.
        assert!(reads_only(&Request::SessionLockQuery));
        assert!(!moves_focus(&Request::SessionLockQuery));
        assert!(!acts_while_locked(&Request::SessionLockQuery));
        // The draw hints belong to the same negative space: they change what
        // a frame is made of, not where the keyboard is or what the session
        // does, and behind a lock screen there is nothing to blur anyway —
        // the windows are not drawn.
        assert!(!moves_focus(&Request::ViewBlur { id: 1, blur: true }));
        assert!(!acts_while_locked(&Request::ViewBlur { id: 1, blur: true }));
    }

    /// The rest of the family the completeness walk below found: a close, a
    /// monitor reconfiguration, and the two panel actions that hand a click to
    /// an application. Asked of the predicate itself, so a variant that slips
    /// back out of the list fails here rather than passing on the source walk.
    #[test]
    fn closing_configuring_and_panel_actions_act_while_locked() {
        assert!(acts_while_locked(&Request::ViewClose { id: 1 }));
        assert!(acts_while_locked(&Request::OutputConfigure(
            OutputConfigure {
                name: "DP-1".to_owned(),
                enabled: None,
                mode: None,
                scale: None,
                transform: None,
                adaptive_sync: None,
                vrr: None,
                mirror: None,
                x: None,
                y: None,
            }
        )));
        assert!(acts_while_locked(&Request::TrayActivate {
            id: "app".to_owned(),
            button: "primary".to_owned(),
            x: 0,
            y: 0,
        }));
        assert!(acts_while_locked(&Request::TrayMenuClick {
            id: "app".to_owned(),
            item: 0,
        }));
        assert!(acts_while_locked(&Request::TrayMenuKey {
            id: "app".to_owned(),
            key: "down".to_owned(),
            item: None,
        }));
        assert!(acts_while_locked(&Request::NotificationAction {
            id: 1,
            action: Some("open".to_owned()),
        }));
    }

    /// What may still be carried out while the session is locked, and why.
    ///
    /// Every request that neither gate refuses has to be named here with the
    /// reason it is harmless behind a lock screen, grouped by family so the
    /// reason is decided once rather than once per message. The gate's own
    /// rule — *act on the host, as the user, or on the session itself* — is
    /// what each reason answers.
    #[rustfmt::skip]
    const ALLOWED_WHILE_LOCKED: &[(&[&str], &str)] = &[
        (
            &[
                "ViewQuery",
                "ClipboardQuery",
                "NotificationList",
                "LauncherQuery",
                "OutputQuery",
                "ExtensionsQuery",
                "SessionLockQuery",
            ],
            "a read: they answer the asker from data the compositor already owns and change nothing",
        ),
        (
            &["SessionQuery"],
            "a read (privileged separately) that withdraws the lock screen and asks the shell to \
             draw it again, which is what a restarted page needs",
        ),
        (
            &["ScreencastRect", "WorkspaceList", "ShellOverlay", "GestureCapture"],
            "the shell's own bookkeeping — what it draws above the windows, its workspace list, \
             the gestures it owns; behind a lock the compositor draws none of it, and none of \
             these start anything",
        ),
        (
            &["ViewLayout", "ViewVisible", "ViewFullscreen", "ViewMaximized", "ViewMinimized",
              "ViewOpacity", "ViewOpacityRule", "ViewCapture", "ViewTearing", "ViewBlur",
              "ViewIdleInhibit", "ViewConfinePointer", "ViewAnrResolve", "ViewDecorations"],
            "changes what a window is or how it is drawn, and a locked screen draws no windows; \
             the one that can touch focus (`set_view_minimized`) carries its own locked guard",
        ),
        (
            &["SessionLock"],
            "locking an already locked session is idempotent; the lock screen and `viewport msg` \
             both use it",
        ),
        (
            &["SessionLockDrawn"],
            "the shell's lock screen cannot be painted without it",
        ),
        (
            &["SessionUnlock"],
            "the only way out; the password goes to PAM, never to the page",
        ),
        (
            &["SessionSave"],
            "the shell's own restore state, which the lock screen writes before quitting",
        ),
        (
            &["OskKey"],
            "the built-in lock screen's own on-screen keyboard (and only that) needs to reach \
             its password field: `apply` allows it while locked only from a supervised shell \
             connection and when the shell-owned lock is drawing, and refuses every other \
             sender with an `osk.key` error; `inject_key` still holds its own lock floor",
        ),
        (
            &["NotificationDismiss", "NotificationExpire", "NotificationForget"],
            "ends or forgets an entry in the compositor's own notification list and tells the \
             sender the popup went; it starts nothing",
        ),
        (
            &["MprisControl", "PowerProfile", "PowerAction", "NetworkScan", "NetworkConnect",
              "NetworkDisconnect", "NetworkRadio", "BluetoothPower", "BluetoothScan",
              "BluetoothDevice", "StatusRefresh", "StatusVolume"],
            "the lock screen's own bar offers media, power, network, Bluetooth and volume, and \
             `power.action` is deliberately outside the gate (see its doc comment); these go \
             through the workers to hardware and services the session already owns",
        ),
        (
            &["TrayMenuClosed", "TrayScroll"],
            "a tray menu the lock screen does not draw, closing or scrolling; neither opens anything",
        ),
        (
            &["OutputConfirm", "OutputRevert", "OutputActive"],
            "answers the monitor countdown the lock screen is being redrawn on, or books which \
             head is active; neither programs a mode",
        ),
        (
            &["OutputHdr"],
            "switches an output's tone mapping; the shell still draws the lock screen over it",
        ),
        (
            &["OutputTestAdd", "OutputTestRemove"],
            "adds or removes a headless test output; a test facility, and it neither takes a real \
             head away nor acts as the user",
        ),
        (
            &["ShellCommand"],
            "asks the shell to do something in its own tree; the shell is already the trust \
             boundary, and its page is what draws the lock screen",
        ),
        (
            &["ConfigGaps", "ConfigBorder", "ConfigWallpaper", "ConfigWallpaperOptions",
              "ConfigDarkMode", "ConfigGameMode", "ConfigCursor", "ConfigMotion", "ConfigGroup",
              "ConfigClock", "ConfigBar", "ConfigBarBlur", "ConfigBarWidgets", "ConfigBarItems",
              "ConfigLogo", "ConfigTutorial", "ConfigTilingMode", "ConfigLayout",
              "ConfigLayoutExtensions", "ConfigFocusCrossesOutputs", "ConfigOsk", "ConfigTray",
              "ConfigClipboardHistory", "ConfigIconTheme", "ConfigTheme", "ConfigRules",
              "ConfigLayerRules", "ConfigDecorations", "ConfigWorkspaces", "ConfigOpacity",
              "ConfigIdle", "ConfigLid", "ConfigKeyboard", "ConfigInput", "ConfigNotifications",
              "ConfigMagnify", "ConfigSave"],
            "changes the compositor's copy of one setting; it runs nothing and moves no keyboard, \
             and the settings panel is what sends them",
        ),
    ];

    /// Every `viewport_ipc::Request` variant, read off the enum's own source.
    ///
    /// `msg.rs` walks the serde names the same way; this one keeps the Rust
    /// identifier, because the gate functions are written in it. The set comes
    /// from the enum rather than a list here, so a new variant cannot be added
    /// without the walk below seeing it.
    fn request_variants() -> Vec<&'static str> {
        viewport_ipc::schema::request_variants()
            .into_iter()
            .map(|variant| variant.ident)
            .collect()
    }

    /// The variants the two locked gates refuse, read off their own source.
    ///
    /// Reading the gate instead of a copy of its list keeps this honest: a
    /// request moved into `acts_while_locked` leaves the allow list at once,
    /// and the walk below fails until the classification agrees.
    fn refused_while_locked() -> Vec<&'static str> {
        const SOURCE: &str = include_str!("apply.rs");
        let mut names = Vec::new();
        for opening in [
            "fn moves_focus(request: &Request) -> bool {",
            "fn acts_while_locked(request: &Request) -> bool {",
        ] {
            let start = SOURCE.find(opening).expect("a request gate");
            let rest = &SOURCE[start..];
            let end = rest.find("\n}\n").expect("the end of the gate");
            names.extend(
                rest[..end]
                    .match_indices("Request::")
                    .filter_map(|(at, marker)| {
                        rest[at + marker.len()..]
                            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                            .next()
                    })
                    .filter(|name| !name.is_empty()),
            );
        }
        names
    }

    /// The lock gate's whole request set, with the reasons.
    ///
    /// `acts_while_locked` grew one variant at a time — `launcher.launch` and
    /// `shell.overview` after an audit, `view.minimized`'s focus half by hand —
    /// and `view.close`, `output.configure`, the tray actions and
    /// `notification.action` were still carried out behind a lock screen.
    ///
    /// This walks every variant of the enum and fails on one that is neither
    /// refused by the gate nor named in `ALLOWED_WHILE_LOCKED`, so the next
    /// acting request someone adds cannot inherit the hole silently.
    #[test]
    fn every_request_is_refused_while_locked_or_allowed_on_purpose() {
        let declared = request_variants();
        assert!(
            declared.len() > 100,
            "the source walk found only {} request variants",
            declared.len()
        );
        let refused = refused_while_locked();
        let allowed: Vec<&str> = ALLOWED_WHILE_LOCKED
            .iter()
            .flat_map(|(names, _)| names.iter().copied())
            .collect();

        let mut unique = allowed.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), allowed.len(), "a request is allowed twice");

        let mut unexplained = Vec::new();
        for variant in &declared {
            let is_refused = refused.iter().any(|name| name == variant);
            let is_allowed = allowed.contains(variant);
            assert!(
                !(is_refused && is_allowed),
                "{variant} is refused by the gate and allowed by the list"
            );
            if !is_refused && !is_allowed {
                unexplained.push(*variant);
            }
        }
        assert!(
            unexplained.is_empty(),
            "neither refused while locked nor allowed on purpose: {unexplained:?} — add each \
             to acts_while_locked, or to ALLOWED_WHILE_LOCKED with why it is harmless"
        );

        for name in &allowed {
            assert!(
                declared.contains(name),
                "allowed while locked but not a Request variant: {name}"
            );
        }
    }

    /// A copy of `source` without whole-line comments, so an invariant about
    /// code cannot be satisfied by prose that quotes the code.
    fn strip_line_comments(source: &str) -> String {
        source
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The braced block that starts at the first `{` at or after `at`.
    fn block_at(source: &str, at: usize) -> &str {
        let open = at + source[at..].find('{').expect("an opening brace");
        let mut depth = 0usize;
        for (offset, ch) in source[open..].char_indices() {
            match ch {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        return &source[open..=open + offset];
                    }
                }
                _ => {}
            }
        }
        panic!("unbalanced braces at byte {at}");
    }

    /// `view.blur` is the message a window rule's `blur` becomes, and it changes
    /// what a frame is made of: the background effect behind the surface
    /// appears or goes with no client commit to carry the change. The arm
    /// cannot be *run* in a unit test — `ViewportState` owns a `Display`, a
    /// `LoopHandle` and a live `Space` — so its contract is pinned where it is
    /// written: it stores the policy, and it marks a frame exactly when the
    /// policy changed. The shell half of the same feature is
    /// `tests/shell.test.js` ("a blur rule sends view.blur"); this is the
    /// compositor half that test cannot reach.
    ///
    /// Both halves matter and a shell-only test passes either way. Store the
    /// policy without the mark and the effect stays as it was until unrelated
    /// damage redraws the window — a rule blur that does nothing on a still
    /// desk. Mark unconditionally and every `view.blur` costs a frame: the
    /// shell re-states this policy on every `view.props`, so a title change
    /// would redraw a window that did not change.
    #[test]
    fn a_blur_rule_change_marks_a_frame_only_when_it_changes() {
        let source = include_str!("apply.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source
            .find("Request::ViewBlur { id, blur } => {")
            .expect("the ViewBlur arm in apply.rs");
        let rest = &source[start..];
        let end = rest
            .find("\n        }\n")
            .expect("the end of the ViewBlur arm");
        let arm = strip_line_comments(&rest[..end]);

        let guard = arm.find("if view.rule_blur != blur").expect(
            "the arm must only act on a change: the shell re-states the policy on every view.props",
        );
        let changed = block_at(&arm, guard);
        assert!(
            changed.contains("view.rule_blur = blur;"),
            "view.blur must store the rule's policy on the view"
        );
        assert!(
            changed.contains("state.needs_render = true;"),
            "a changed blur policy must mark a frame, or the effect is not drawn in or out"
        );
        assert_eq!(
            arm.matches("state.needs_render = true;").count(),
            1,
            "the mark belongs to the change guard alone; anywhere else it is a frame no rule asked for"
        );
    }

    /// `view.query` is the request a page makes when it loads, and the only
    /// chance a reloaded shell — or a restarted shell process — has to learn
    /// about a window flagged before it existed. The flag lives in the
    /// compositor, so the reply has to carry it: without the replay the dialog
    /// is gone for good while the window stays flagged, and the window is
    /// never asked about again.
    ///
    /// The arm cannot be *run* here — `ViewportState` owns a `Display`, a
    /// `LoopHandle` and a live `Space` — so its contract is pinned where it is
    /// written. The behaviour is `tests/anr_dialog.rs`.
    #[test]
    fn view_query_replays_the_not_responding_dialogs() {
        let source = include_str!("apply.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source
            .find("Request::ViewQuery { since } => {")
            .expect("the ViewQuery arm in apply.rs");
        let rest = &source[start..];
        let end = rest
            .find("Request::BackgroundFocus => {")
            .expect("the end of the ViewQuery arm");
        let arm = strip_line_comments(&rest[..end]);
        assert!(
            arm.contains("state.replay_anr();"),
            "view.query must replay view.anr: a reloaded shell has no other way to \
             learn of a dialog that is still up"
        );
    }

    /// `output.test_add` appends a 1920-wide virtual head to the right of
    /// everything, so an unbounded loop marches the desk past the frame the
    /// shell can allocate (`MAX_MODE_DIM`) one innocent head at a time. The
    /// arm refuses at the cap and checks the extent `add` would leave before
    /// plugging anything in — pinned on the source, since running the arm
    /// needs a `ViewportState` with a loop and a display.
    #[test]
    fn output_test_add_is_capped_and_extent_checked() {
        let source = include_str!("apply.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source
            .find("Request::OutputTestAdd => {")
            .expect("the OutputTestAdd arm in apply.rs");
        let rest = &source[start..];
        let end = rest
            .find("Request::OutputTestRemove { name } => {")
            .expect("the end of the OutputTestAdd arm");
        let arm = strip_line_comments(&rest[..end]);

        assert!(
            arm.contains("MAX_VIRTUAL_OUTPUTS"),
            "the virtual outputs have to be capped, or a loop marches the desk \
             past one frame head by head"
        );
        assert!(
            arm.contains("layout_extent_ok(extent)"),
            "the extent the new head makes with the desk has to be checked \
             before anything is plugged in"
        );
        assert!(
            arm.contains("layout_rect_ok("),
            "the new head's own rectangle has to be checked against the layout bound"
        );
        assert!(
            arm.contains("headless.mode()"),
            "the size checked has to be the headless mode add programs, not a live head's mode"
        );
        assert!(
            arm.contains("state.advertise_outputs();"),
            "a virtual hotplug has to advertise the changed head list to output-management clients"
        );
        let cap = arm.find("MAX_VIRTUAL_OUTPUTS").expect("the cap");
        let add = arm
            .find("crate::headless::add(state)")
            .expect("the plug-in");
        assert!(
            cap < add,
            "the cap and the extent check have to run before the head is created"
        );
    }

    /// `view.visible true` is not enough to put a window back on the desk.
    ///
    /// The shell sends it for every window of the desk it switches to, the
    /// minimized ones included. Mapping on `placed && mapped` alone put a
    /// window the person had put away back into the `Space`: rendered again,
    /// hit-testable, and stacked on top of the focused window, while its own
    /// frame said it was minimized. The rule is a free function so it can be
    /// run here — the arm around it needs a `ViewportState`, which owns a
    /// `Display`, a `LoopHandle` and a live `Space`.
    #[test]
    fn a_minimized_view_is_not_mapped_back_by_view_visible() {
        assert!(
            visible_maps_into_space(true, true, false),
            "a placed, mapped, un-minimized window comes back with its desk"
        );
        assert!(
            !visible_maps_into_space(true, true, true),
            "a minimized window must stay out of the Space: it is not drawn, \
             not hit-tested, and not stacked over the focused one"
        );
        // The two facts that were already checked stay checked.
        assert!(
            !visible_maps_into_space(true, false, false),
            "an unmapped window"
        );
        assert!(
            !visible_maps_into_space(false, true, false),
            "an unplaced window"
        );
    }

    /// A save's sender is remembered only until the save's fate is known.
    ///
    /// The map exists to answer a *failure* to the client that sent the save,
    /// so an entry whose generation has landed — or was superseded before the
    /// writer took it — has nothing left to wait for. Only the failure path
    /// used to remove one, which grew the map by an entry per save for the
    /// life of the process. Generations of this test's own, because the map is
    /// process-wide and these tests run in parallel.
    #[test]
    fn a_settled_saves_sender_is_forgotten() {
        const LANDED: u64 = 9_000_001;
        const FAILED: u64 = 9_000_002;

        // A deduped identical blob is accepted as generation 0 and has no
        // sender of its own: the earlier save's is answered for the same bytes.
        note_session_save_sender(0, 7);
        assert_eq!(
            session_save_sender(0),
            None,
            "a deduped save records no sender"
        );

        // Written: nothing left to answer, so the entry goes.
        note_session_save_sender(LANDED, 7);
        forget_session_save_senders([LANDED]);
        assert_eq!(
            session_save_sender(LANDED),
            None,
            "a save whose bytes landed has no failure left to answer"
        );

        // Failed: the entry is still there for the report to answer with, and
        // pruning another generation does not take it.
        note_session_save_sender(FAILED, 7);
        forget_session_save_senders([LANDED]);
        assert_eq!(
            session_save_sender(FAILED),
            Some(7),
            "a failed save's sender is still owed its error event"
        );
    }

    /// A compositor state with the headless subsystem up and no virtual
    /// outputs of its own yet.
    fn headless_state() -> (
        smithay::reexports::calloop::EventLoop<'static, ViewportState>,
        ViewportState,
    ) {
        let mut event_loop =
            smithay::reexports::calloop::EventLoop::<ViewportState>::try_new().expect("event loop");
        let display =
            smithay::reexports::wayland_server::Display::<ViewportState>::new().expect("display");
        let mut state = ViewportState::new(&mut event_loop, display, None, false).expect("state");
        crate::headless::ensure_subsystem(&mut state).expect("headless subsystem");
        (event_loop, state)
    }

    fn virtual_outputs(state: &ViewportState) -> usize {
        state
            .headless
            .as_ref()
            .map(|headless| headless.outputs.len())
            .unwrap_or(0)
    }

    /// A virtual output whose rectangle would fall past the layout coordinate
    /// bound must be refused before `add` creates it, even though the desk's
    /// overall extent still fits one frame. This is reachable before any
    /// virtual head exists (the extent check used to be skipped there) and
    /// after one was placed near the edge.
    #[test]
    fn output_test_add_refuses_a_head_past_the_layout_bound() {
        let (_loop, mut state) = headless_state();
        let first = crate::headless::add(&mut state).expect("a first virtual head");
        let output = state.any_output_by_name(&first).expect("the head");
        state.map_output_at(
            &output,
            (crate::output_management::MAX_LAYOUT_COORD - 100, 0),
        );
        let before = virtual_outputs(&state);

        apply(&mut state, Request::OutputTestAdd);

        assert_eq!(
            virtual_outputs(&state),
            before,
            "a virtual output past the coordinate bound must be refused"
        );
    }

    /// The size `add` will use is the headless subsystem's own mode, even
    /// after an existing virtual head has been configured to a different
    /// one. Reading a live head's mode made the extent check decide about
    /// the wrong rectangle: a resized 14000-wide head was treated as if the
    /// next head would also be 14000 wide (28000 > one frame) and refused,
    /// while `add` actually programs the 1920 headless mode (15920, fits).
    #[test]
    fn output_test_add_checks_the_headless_mode_not_a_resized_head() {
        let (_loop, mut state) = headless_state();
        let first = crate::headless::add(&mut state).expect("a first virtual head");
        let output = state.any_output_by_name(&first).expect("the head");
        let resized = smithay::output::Mode {
            size: (14_000, 1000).into(),
            refresh: 60_000,
        };
        output.change_current_state(Some(resized), None, None, None);
        state.map_output_at(&output, (0, 0));

        apply(&mut state, Request::OutputTestAdd);

        assert_eq!(
            virtual_outputs(&state),
            2,
            "the extent check must use the headless mode add actually programs"
        );
    }

    /// Both directions of virtual hotplug have to advertise the new head list
    /// (`wlr-output-management`) as well as tell the shell the layout; a head
    /// added or removed behind that protocol's back leaves clients holding
    /// heads that do not exist.
    #[test]
    fn virtual_hotplug_advertises_outputs() {
        let source = include_str!("apply.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let add_start = source
            .find("Request::OutputTestAdd => {")
            .expect("the OutputTestAdd arm");
        let remove_start = source
            .find("Request::OutputTestRemove { name } => {")
            .expect("the OutputTestRemove arm");
        let after_remove = source[remove_start..]
            .find("// The shell drew the notification")
            .map(|at| remove_start + at)
            .expect("the end of the OutputTestRemove arm");
        for (what, arm) in [
            ("add", &source[add_start..remove_start]),
            ("remove", &source[remove_start..after_remove]),
        ] {
            let arm = strip_line_comments(arm);
            assert!(
                arm.contains("state.advertise_outputs();"),
                "output.test_{what} must advertise the changed output list"
            );
        }
    }

    /// `output.active` names where new windows go and which output reports
    /// itself active, so it must refuse a physical head that is not an enabled
    /// logical output: a mirror sink and a disabled head are both absent from
    /// the Space, and naming either made `output_infos` report no active
    /// output at all.
    #[test]
    fn output_active_only_names_a_mapped_enabled_head() {
        let (_loop, mut state) = headless_state();
        let first = crate::headless::add(&mut state).expect("a first virtual head");
        let sink_name = crate::headless::add(&mut state).expect("a virtual mirror sink");
        let off_name = crate::headless::add(&mut state).expect("a virtual head to switch off");
        let sink = state.any_output_by_name(&sink_name).expect("the sink");
        state
            .configure_mirror(&sink, Some(&first))
            .expect("matching virtual heads mirror");
        let off = state.any_output_by_name(&off_name).expect("the third head");
        state.set_output_enabled(&off, false);

        apply(
            &mut state,
            Request::OutputActive {
                name: first.clone(),
            },
        );
        assert_eq!(state.active_output.as_deref(), Some(first.as_str()));

        apply(
            &mut state,
            Request::OutputActive {
                name: sink_name.clone(),
            },
        );
        assert_eq!(
            state.active_output.as_deref(),
            Some(first.as_str()),
            "a mirror sink is not an active desktop output"
        );

        apply(
            &mut state,
            Request::OutputActive {
                name: off_name.clone(),
            },
        );
        assert_eq!(
            state.active_output.as_deref(),
            Some(first.as_str()),
            "a disabled head is not an active desktop output"
        );
    }

    /// Exiting the overview must undo only the views the overview actually
    /// laid out, and must mark a frame for the reset it performed.
    #[test]
    fn leaving_the_overview_undoes_only_overview_layouts_and_marks_a_frame() {
        use crate::handlers::test_client::Harness;

        let mut h = Harness::new("overview-exit");
        let (overviewed, _, _, _, _) = h.create_and_map(400, 300, "overview-a");
        let (hidden, _, _, _, _) = h.create_and_map(400, 300, "overview-b");

        let box_ = viewport_ipc::geometry::PartialBox {
            x: Some(10),
            y: Some(20),
            width: Some(400),
            height: Some(300),
        };
        let clip = viewport_ipc::geometry::PartialBox {
            x: Some(10),
            y: Some(20),
            width: Some(200),
            height: Some(150),
        };
        let clip_box = viewport_ipc::geometry::Box::new(10, 20, 200, 150);
        let frame = viewport_ipc::geometry::Box::new(10, 20, 400, 300);

        // A window hidden through the overview keeps the ordinary floating
        // frame and clip it went in with; it never receives an overview
        // layout.
        h.state
            .handle_request(Request::ViewLayout(viewport_ipc::request::ViewLayout {
                id: hidden,
                box_,
                scale: None,
                clip: Some(clip),
                frame: Some(frame),
                floating: true,
                square: false,
            }));
        assert_eq!(h.state.views.get(hidden).unwrap().clip, Some(clip_box));

        h.state
            .handle_request(Request::ShellOverview { active: true });
        h.state
            .handle_request(Request::ViewLayout(viewport_ipc::request::ViewLayout {
                id: overviewed,
                box_,
                scale: Some(0.5),
                clip: Some(clip),
                frame: None,
                floating: false,
                square: false,
            }));
        let view = h.state.views.get(overviewed).unwrap();
        assert!(view.overview_scaled, "the overview layout was recorded");
        assert_eq!(view.scale, 0.5);
        assert_eq!(view.clip, Some(clip_box));

        h.state.needs_render = false;
        h.state
            .handle_request(Request::ShellOverview { active: false });

        let a = h.state.views.get(overviewed).unwrap();
        assert_eq!(a.scale, 1.0, "the thumbnail scale is reset");
        assert!(a.clip.is_none(), "the thumbnail clip is cleared");
        assert!(a.frame.is_none());
        assert!(!a.overview_scaled);
        assert!(
            h.state.needs_render,
            "resetting an overview-scaled view without a client commit has to mark a frame"
        );

        let b = h.state.views.get(hidden).unwrap();
        assert_eq!(b.scale, 1.0);
        assert_eq!(
            b.clip,
            Some(clip_box),
            "a clip from a view the overview never laid out must survive the exit"
        );
        assert_eq!(
            b.frame,
            Some(frame),
            "a floating frame from a view the overview never laid out must survive the exit"
        );
        assert!(b.floating);
        assert!(!b.overview_scaled);

        // A repeated `active: false` is not an overview exit: it must not
        // strip that same state or ask for a frame.
        h.state.needs_render = false;
        h.state
            .handle_request(Request::ShellOverview { active: false });
        assert!(!h.state.needs_render);
        assert_eq!(h.state.views.get(hidden).unwrap().frame, Some(frame));
        assert_eq!(h.state.views.get(hidden).unwrap().clip, Some(clip_box));
    }
}
