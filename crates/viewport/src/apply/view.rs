// SPDX-License-Identifier: GPL-3.0-or-later
//
// View placement, focus, and window state transitions (`view.layout`,
// `view.focus`, fullscreen/maximized/minimized).

use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel;
use smithay::utils::SERIAL_COUNTER;
use smithay::wayland::shell::xdg::ToplevelSurface;

use crate::state::ViewportState;
use crate::views::{Configured, NO_VIEW};

/// Resolve the output geometry a fullscreen window should cover: the client's
/// requested `wl_output` if present, then the output the window is already on,
/// then the fallback output for a newly opened view.
pub(crate) fn fullscreen_output_geometry(
    state: &ViewportState,
    window: &smithay::desktop::Window,
    requested: Option<&smithay::reexports::wayland_server::protocol::wl_output::WlOutput>,
) -> Option<smithay::utils::Rectangle<i32, smithay::utils::Logical>> {
    let output = requested
        .and_then(smithay::output::Output::from_resource)
        .or_else(|| state.space.outputs_for_element(window).into_iter().next())
        .or_else(|| state.output_by_name(&state.output_for_new_view()));
    output.and_then(|output| state.space.output_geometry(&output))
}

/// Configure an X11 window to cover its output, at the moment fullscreen is
/// granted to it.
///
/// `view_layout` will not configure a fullscreen X11 window at all — the
/// rectangles it sees while anything is animating are ones wine reads as its
/// handshake having been refused, and drops back out of fullscreen on
/// (`apply: stop configuring a fullscreen X11 window from the layout`). That
/// guard is about the journey; the destination still has to be sent once, and
/// the note over the skip assumed the request path already had — which was
/// only ever true for a client that sized its own window before mapping (a
/// wine game, `mpv --fullscreen`). A window the SHELL fullscreened — the
/// `window.fullscreen` chord, `view.fullscreen` over the socket — was granted
/// the state, lost its frame, and stayed exactly the size it was: a
/// borderless tile instead of a covered output.
///
/// EWMH's answer for every client, whichever way it got here: "The window
/// MUST be resized to the size of the monitor." One configure per grant, at
/// the output the window is on, deduplicated against `last_configure` so a
/// client already holding this rectangle — a game that mapped at the output's
/// size — is told nothing at all. Wine counts configures.
pub(crate) fn configure_x11_fullscreen(state: &mut ViewportState, id: u32) {
    let Some(view) = state.views.get(id) else {
        return;
    };
    let Some(x11) = view.window.x11_surface().cloned() else {
        // The xdg side needs nothing here: `view_layout` configures a
        // toplevel's size whether it is fullscreen or not.
        return;
    };
    let min = view.min_size();
    let Some(geometry) = fullscreen_output_geometry(state, &view.window, None) else {
        return;
    };
    // Clamped exactly as `view_layout` clamps what the shell asks for: a
    // client configured under its minimum is entitled to ignore it, and a
    // window that ignores this one is the bug again.
    let (width, height) = configure_size((geometry.size.w, geometry.size.h), min);
    let rect = smithay::utils::Rectangle::new(geometry.loc, (width, height).into());
    // This send is immediate, outside the coalescing the batch applies to
    // `view_layout` configures — and it supersedes any tiled rectangle an
    // earlier layout in the same IPC batch queued in
    // `pending_x11_configure`. Left in place, that stale rectangle would
    // flush at batch end, after this one, and resize the now-fullscreen
    // window back to its tile. Cleared before the dedup below for the same
    // reason: a client already holding the fullscreen rectangle still must
    // not be sent the tiled one behind it.
    if let Some(view) = state.views.get_mut(id) {
        view.pending_x11_configure = None;
    }
    if x11.last_configure() == rect {
        return;
    }
    if let Err(e) = x11.configure(rect) {
        tracing::warn!("could not configure an X11 window into fullscreen: {e}");
    }
}

/// Set or unset one state bit in an xdg toplevel's pending state.
///
/// Only the state flip: the caller keeps its own configure — `send_configure`
/// when answering a client's request, `send_pending_configure` when applying
/// state from elsewhere — so the timing of each path is unchanged.
pub(crate) fn set_toplevel_state(toplevel: &ToplevelSurface, state: xdg_toplevel::State, on: bool) {
    toplevel.with_pending_state(|pending| {
        if on {
            pending.states.set(state);
        } else {
            pending.states.unset(state);
        }
    });
}

/// Apply fullscreen state to either kind of managed client.
///
/// Resizing the hole is not enough: applications rearrange their own layout
/// when this state changes. Shared by shell IPC and foreign-toplevel requests
/// so neither path can update only the frame around the client.
pub(crate) fn set_view_fullscreen(state: &mut ViewportState, id: u32, fullscreen: bool) -> bool {
    let Some(window) = state.views.get(id).map(|view| view.window.clone()) else {
        return false;
    };
    if let Some(toplevel) = window.toplevel() {
        set_toplevel_state(toplevel, xdg_toplevel::State::Fullscreen, fullscreen);
        if fullscreen {
            let configured = state.views.get(id).and_then(|view| {
                fullscreen_output_geometry(state, &view.window, None).map(|geometry| {
                    configure_size((geometry.size.w, geometry.size.h), view.min_size())
                })
            });
            if let Some((w, h)) = configured {
                toplevel.with_pending_state(|pending| {
                    pending.size = Some((w, h).into());
                });
                state.sync_configured_size(id, w, h);
            }
        }
        state.queue_view_configure(id);
    } else if let Some(x11) = window.x11_surface() {
        if let Err(e) = x11.set_fullscreen(fullscreen) {
            tracing::warn!("could not set fullscreen on an X11 window: {e}");
            return false;
        }
        // The state alone is not the resize. See `configure_x11_fullscreen`:
        // the layout will not configure this window again while it is
        // fullscreen, so the covering rectangle has to come from here.
        if fullscreen {
            configure_x11_fullscreen(state, id);
        }
    } else {
        return false;
    }

    state.foreign_management_state.set_state(
        id,
        state.focused == id,
        state.view_is_maximized(id),
        state.view_is_minimized(id),
        fullscreen,
    );
    state.needs_render = true;
    // Fullscreen is the property auto-HDR reads, and this is the
    // compositor-driven half of the change: a shell `view.fullscreen` or a
    // taskbar's foreign-toplevel request. The client-request paths mark the
    // same re-evaluation through `notify_fullscreen`; without it here, an HDR
    // game put fullscreen by either of these kept the screen in SDR until
    // something else happened to move.
    state.auto_hdr_pending = true;
    true
}

/// Apply maximized state to either kind of managed client.
pub(crate) fn set_view_maximized(state: &mut ViewportState, id: u32, maximized: bool) -> bool {
    let Some(window) = state.views.get(id).map(|view| view.window.clone()) else {
        return false;
    };
    if let Some(toplevel) = window.toplevel() {
        set_toplevel_state(toplevel, xdg_toplevel::State::Maximized, maximized);
        state.queue_view_configure(id);
    } else if let Some(x11) = window.x11_surface() {
        if let Err(e) = x11.set_maximized(maximized) {
            tracing::warn!("could not set maximized on an X11 window: {e}");
            return false;
        }
    } else {
        return false;
    }

    state.foreign_management_state.set_state(
        id,
        state.focused == id,
        maximized,
        state.view_is_minimized(id),
        state.view_is_fullscreen(id),
    );
    true
}

/// Set compositor-owned minimize state and mirror it to Xwayland and observers.
pub(crate) fn set_view_minimized(state: &mut ViewportState, id: u32, minimized: bool) -> bool {
    let Some(window) = state.views.get(id).map(|view| view.window.clone()) else {
        return false;
    };

    if let Some(x11) = window.x11_surface() {
        if let Err(e) = x11.set_hidden(minimized) {
            tracing::warn!("could not set hidden state on an X11 window: {e}");
            return false;
        }
    }
    let was_minimized = state.views.get(id).is_some_and(|view| view.minimized);
    if let Some(view) = state.views.get_mut(id) {
        view.minimized = minimized;
    }
    // A minimized window is not the fullscreen HDR one any more, and a
    // restored one may be: the same re-evaluation `notify_fullscreen` asks
    // for, on the other property the auto-HDR filter reads.
    state.auto_hdr_pending = true;

    state.foreign_management_state.set_state(
        id,
        state.focused == id && !minimized,
        state.view_is_maximized(id),
        minimized,
        state.view_is_fullscreen(id),
    );

    // Not while locked. `state.focused` still names the window the keyboard
    // had before the lock, so a `view.minimized` for it would drop keyboard
    // focus off the lock screen exactly as a `view.focus` would — and the
    // lock gates above do not reach `set_view_minimized`, because it is also
    // called from `minimize_request` on the client's own ask. A lock screen
    // that can be unfocused from a socket message is a password going
    // nowhere.
    if minimized && state.focused == id && !state.locked {
        if let Some(keyboard) = state.seat.get_keyboard() {
            let serial = SERIAL_COUNTER.next_serial();
            keyboard.set_focus(
                state,
                Option::<crate::keyboard_focus::KeyboardFocus>::None,
                serial,
            );
        }
        state.notify_focus(NO_VIEW);
    }
    if minimized {
        // The keyboard has left, and with it any capture the window held. A
        // game that locked the pointer and was put away otherwise keeps the
        // cursor hidden and the next click, with no window on screen to
        // release it from.
        state.release_capture_of(id);
        // Out of the Space, as `view.visible false` leaves it: Space holds
        // only mapped+placed windows, and hiding depended entirely on the
        // shell also sending `visible false`. A bare `view.minimized` left
        // the window rendered and hit-testable, and the next layout mapped
        // it back (`view_layout` sets `visible = true` unconditionally).
        // The way back is the mirror arm below, for a window the shell
        // still shows; a hidden one waits for its `visible`/layout return.
        let window = state.views.get(id).map(|view| view.window.clone());
        if let Some(window) = window {
            state.space.unmap_elem(&window);
        }
        // The renderer draws from the Space, and no client commits for
        // being minimized: without this the minimized window's last frame
        // stayed on screen until something else redrew.
        state.needs_render = true;
        // What the pointer was on is gone from the Space, so the leave is
        // owed whether or not the window held a capture — the same
        // recompute the `visible false` arm runs.
        let _ = state.refresh_pointer_focus();
    } else if was_minimized {
        // Back into the Space, mirroring the minimized arm above and the
        // `view.visible true` arm in `apply`: minimizing unmapped the
        // window, and merely clearing the flag left a placed, shown
        // window invisible — nothing draws outside the Space — and made
        // the restack `focus_view` runs next a no-op (it raises an
        // element the Space no longer holds, and the workspace warp's
        // `element_bbox` found nothing to centre on). Only a window the
        // shell still shows comes back this way: a hidden one (another
        // workspace) stays out until `visible`/layout returns it, exactly
        // as the layout path refuses a minimized window. Mapping stacks
        // on top, so restack puts the floats back over it, and the
        // renderer needs the same mark the unmap got.
        let back = state.views.get(id).and_then(|view| {
            (view.placed && view.mapped && view.visible)
                .then(|| (view.window.clone(), (view.box_.x, view.box_.y)))
        });
        if let Some((window, location)) = back {
            state.space.map_element(window, location, false);
            state.restack();
            state.needs_render = true;
            // The mirror of the minimize arm's refresh above: the window is
            // under the pointer again, and without recomputing, hover and
            // scroll keep going to the stale target until motion.
            let _ = state.refresh_pointer_focus();
        }
    }
    true
}

/// The size to configure a client with for a rectangle the shell asked for.
///
/// Never below what the client says it can handle: a client configured under
/// its minimum is entitled to ignore the configure and commit whatever size it
/// likes, which leaves the window overflowing the hole the shell drew with the
/// two unable to agree (`src/xdg_shell.c:855`). Zero on an axis means
/// unconstrained.
pub(crate) fn configure_size(box_: (i32, i32), min: (i32, i32)) -> (i32, i32) {
    (box_.0.max(min.0), box_.1.max(min.1))
}

/// Keep the clip the shell meant, drop one that cannot be one.
///
/// A window is cropped to the hole the shell drew for it so that a window
/// scrolled half off its column, or mid-animation, cannot paint over its
/// neighbours — and a column scrolled *entirely* out of its strip is cropped to
/// nothing on purpose. That empty crop is how the scrolling layout hides the
/// columns on either side of the focused one, so it is honoured: drawing such a
/// window "uncropped to be safe" is how a column from the right monitor ends up
/// painted onto the left one.
///
/// What cannot be an intended crop is one with area that does not meet the
/// window at all: the shell computes the clip as an intersection with the area
/// reserved for windows, and an intersection that misses its own rectangle
/// means the rectangle and the area disagreed — the window would be cropped
/// away while the shell's frame stayed drawn, which is the see-through hole
/// with a border around it. That one is dropped, once per window, so the
/// window is visible while the disagreement is still worth a warning.
fn usable_clip(
    id: u32,
    clip: Option<viewport_ipc::geometry::Box>,
    box_: viewport_ipc::geometry::Box,
    warn: bool,
) -> Option<viewport_ipc::geometry::Box> {
    let clip = clip?;
    // Empty in either direction: the shell means "none of this window".
    // Honoured exactly as sent, which is the whole point of a crop — but
    // only down to empty: a *negative* dimension means the same thing and
    // is clamped here, because the rectangle the renderer builds from the
    // clip carries a size that is only ever non-negative, and a hostile or
    // merely buggy `view.layout` must not turn one into a debug-build panic
    // or, in a release build, a rectangle whose far edge is below its
    // origin. The zero it becomes is the documented spelling of the same
    // "none of this window", so nothing downstream has to know the
    // difference.
    if clip.width <= 0 || clip.height <= 0 {
        // The empty crop is honoured only where the box itself was
        // accepted: an origin past the layout bound would otherwise be
        // stored and rebuilt into a `Rectangle` by the renderer unchecked,
        // the same far-edge escape `layout_rect_ok` guards for `box_` and
        // `frame`. Outside the bound the crop is dropped like a misplaced
        // one, and the window is drawn uncropped.
        if !crate::output_management::layout_coord_ok(clip.x)
            || !crate::output_management::layout_coord_ok(clip.y)
        {
            if warn {
                tracing::warn!(
                    "view {id}: the shell clipped it to an empty rectangle outside the \
                     accepted layout (at {:+}{:+}); drawing it uncropped",
                    clip.x,
                    clip.y
                );
            }
            return None;
        }
        return Some(viewport_ipc::geometry::Box {
            width: clip.width.max(0),
            height: clip.height.max(0),
            ..clip
        });
    }
    // A clip with area must lie inside the same far-edge bound as the box
    // and the frame: `layout_rect_ok` in i64, so a clip at/near `i32::MAX`
    // survived the saturating meets-test above verbatim and reached the
    // renderer's `Rectangle` unchecked — and the origin translation in
    // `view_layout` can itself saturate a coordinate to `i32::MAX`. Dropped
    // with the same warning as a clip that does not meet its window.
    if !crate::output_management::layout_rect_ok(clip.x, clip.y, clip.width, clip.height) {
        if warn {
            tracing::warn!(
                "view {id}: the shell clipped it to a rectangle outside the accepted \
                 layout ({}x{} at {:+}{:+}); drawing it uncropped",
                clip.width,
                clip.height,
                clip.x,
                clip.y
            );
        }
        return None;
    }
    let right = clip.x.saturating_add(clip.width);
    let bottom = clip.y.saturating_add(clip.height);
    let box_right = box_.x.saturating_add(box_.width);
    let box_bottom = box_.y.saturating_add(box_.height);
    let meets = clip.x < box_right && clip.y < box_bottom && right > box_.x && bottom > box_.y;
    if meets {
        return Some(clip);
    }
    if warn {
        tracing::warn!(
            "view {id}: the shell clipped it to a rectangle that does not meet it \
             ({}x{} at {:+}{:+} against {}x{} at {:+}{:+}); drawing it uncropped",
            clip.width,
            clip.height,
            clip.x,
            clip.y,
            box_.width,
            box_.height,
            box_.x,
            box_.y
        );
    }
    None
}

pub(super) fn view_layout(
    state: &mut ViewportState,
    mut layout: viewport_ipc::request::ViewLayout,
) {
    // Out of the page's coordinates and into the layout's, before anything is
    // resolved against a rectangle that is already in the layout's.
    //
    // See `ViewportState::dispatch_origin`. A desktop confined to the second
    // monitor lays out from (0, 0), because that is where its document starts,
    // and a window placed at those numbers lands on the *first* monitor — while
    // the frame the shell drew for it, being part of the page, is offset
    // correctly and appears on the second. A border with no window in it, and a
    // window where nothing asked for one.
    //
    // Positions only: a width is a width wherever the page begins.
    let origin = state.dispatch_origin;
    let asked = (layout.box_.x, layout.box_.y);
    if origin.x != 0 || origin.y != 0 {
        // Saturating rather than wrapping: these numbers come off the socket,
        // where serde takes an i32, and the origin is the real position of
        // the monitor the shell lives on. A page coordinate near i32::MAX is
        // nonsense but arrives without complaint, and adding to it used to
        // wrap in a release build — putting the window back on the first
        // monitor, the exact bug this translation is here to prevent — and
        // panic in a debug one. Clamped to the edge of the coordinate space,
        // a nonsense rectangle stays nonsense without taking the desktop
        // with it.
        layout.box_.x = layout.box_.x.map(|x| x.saturating_add(origin.x));
        layout.box_.y = layout.box_.y.map(|y| y.saturating_add(origin.y));
        if let Some(clip) = layout.clip.as_mut() {
            clip.x = clip.x.map(|x| x.saturating_add(origin.x));
            clip.y = clip.y.map(|y| y.saturating_add(origin.y));
        }
        if let Some(frame) = layout.frame.as_mut() {
            frame.x = frame.x.saturating_add(origin.x);
            frame.y = frame.y.saturating_add(origin.y);
        }
    }

    let Some(view) = state.views.get(layout.id) else {
        return;
    };
    if !view.mapped {
        return;
    }
    // A minimized window is out of the Space and stays out until it is
    // un-minimized (`focus_view` is the only way back, alongside an explicit
    // `view.minimized false`). Layout guards on `mapped` alone, so without
    // this a bare `view.minimized` — one not paired with `view.visible
    // false` — was silently un-minimized here by the `visible = true` and
    // `map_element` below, rendered and hit-testable again.
    if view.minimized {
        return;
    }
    let Some(mut resolved) = layout.resolve(view.box_) else {
        // A degenerate box is dropped without an error, as in the C build.
        return;
    };
    // Keep the window's own rectangle inside the same ±2^20 layout bound that
    // outputs, frames, and overlays already enforce, so extreme coordinates
    // cannot propagate into Space placement, X11 configure, or slide math.
    if !crate::output_management::layout_rect_ok(
        resolved.box_.x,
        resolved.box_.y,
        resolved.box_.width,
        resolved.box_.height,
    ) {
        tracing::warn!(
            "view {}: the shell named a box outside the accepted layout ({}x{} at {:+}{:+}); ignoring",
            layout.id,
            resolved.box_.width,
            resolved.box_.height,
            resolved.box_.x,
            resolved.box_.y
        );
        return;
    }
    // A clip with no area in it cuts every surface the window has away. Its
    // frame is the shell's and stays drawn, so what is left is exactly the
    // reported see-through window: a frame with the desktop showing through it.
    // It is never a crop worth honouring — the shell computes the clip from the
    // hole it drew against the area reserved for windows, so an empty
    // intersection means that area and the rectangle disagree, and cropping to
    // it is the one answer that cannot be right.
    let asked_clip = resolved.clip;
    let warn = !state
        .views
        .get(layout.id)
        .is_some_and(|view| view.clip_mismatch_warned);
    resolved.clip = usable_clip(layout.id, asked_clip, resolved.box_, warn);
    // Remembered so a shell that keeps sending the same disagreement does not
    // fill the log while the window is being dragged; a later layout that
    // agrees again clears it, so a recurrence is still said out loud.
    let mismatch = asked_clip.is_some() && resolved.clip.is_none();

    // Where the window ended up, in the layout's coordinates, and where the
    // page asked for it. The first question whenever a window is on the wrong
    // screen, and the two differ by exactly the page's origin.
    tracing::debug!(
        "view {}: placed at {}x{}{:+}{:+}; the page asked for {:?},{:?} from {:+}{:+}",
        layout.id,
        resolved.box_.width,
        resolved.box_.height,
        resolved.box_.x,
        resolved.box_.y,
        asked.0,
        asked.1,
        origin.x,
        origin.y
    );

    let window = view.window.clone();

    // Never ask a client for less than it says it can handle.
    //
    // A client configured below its minimum is entitled to ignore it and
    // commit whatever size it likes, which leaves the window overflowing the
    // hole the shell drew, with the layout and the reality unable to agree
    // (`src/xdg_shell.c:855`).
    let toplevel = window.toplevel().cloned();
    let (width, height) =
        configure_size((resolved.box_.width, resolved.box_.height), view.min_size());

    state.last_layout = Some(std::time::Instant::now());
    let overview = state.overview;
    let view = state.views.get_mut(layout.id).expect("just looked it up");
    // Whether this layout moves the window: the screen a fullscreen view covers
    // is decided from this rectangle, so a window carried to another monitor —
    // fullscreen the whole way, its state and its switch's owner unchanged —
    // only shows up here. Read before the rectangle is replaced.
    let moved = view.box_ != resolved.box_;
    // Everything the renderer draws from this window, before this layout is
    // applied. The question the end of this function answers is whether any
    // of it is about to change; see the note there.
    let was = (
        view.box_,
        view.scale,
        view.clip,
        view.frame,
        view.floating,
        view.square,
        view.visible,
        view.placed,
    );
    view.box_ = resolved.box_;
    view.scale = resolved.scale;
    view.clip = resolved.clip;
    view.overview_scaled = overview;
    // Absent means there is nothing of this window's frame that has to be
    // drawn above anything, which is every tiled window. Bounded, because
    // the frame build subtracts the output's origin from it in raw `i32`
    // (the redaction bounds, beside the border sides that are widened
    // already): the same reason the overlay rectangles are bounded, and a
    // frame at the wire's floor against a monitor at a positive origin is
    // a subtraction that panics in a debug build. A frame outside the
    // accepted layout is dropped with a word rather than refusing the
    // layout — the window is still placed, and the next layout the shell
    // sends carries a fresh frame — exactly as a clip that cannot meet its
    // window is.
    let frame = layout.frame.filter(|frame| {
        let ok =
            crate::output_management::layout_rect_ok(frame.x, frame.y, frame.width, frame.height);
        if !ok {
            tracing::warn!(
                "view {}: the shell named a frame rectangle outside the \
                 accepted layout ({}x{} at {:+}{:+}); drawing the window without it",
                layout.id,
                frame.width,
                frame.height,
                frame.x,
                frame.y
            );
        }
        ok
    });
    view.frame = frame;
    view.floating = layout.floating;
    // Smart radius: the shell drew this one square, so the compositor must not
    // cut a corner off the client that the frame around it no longer has.
    view.square = layout.square;
    view.placed = true;
    view.clip_mismatch_warned = mismatch;
    // A rectangle un-hides a window, as in C (`src/xdg_shell.c:832`).
    //
    // The shell hides a window by sending `view.visible false` — that is what
    // a workspace switch is — and shows it again by laying it out, without
    // sending `visible` a second time. Treating those as independent left a
    // window hidden for the rest of the session: the shell kept drawing its
    // frame, because as far as the shell is concerned it is on screen, and
    // the compositor drew nothing inside it.
    view.visible = true;
    // The rectangle the client is about to be placed at, position included.
    // Two gates come out of the record: `resize`, on the size half alone,
    // because a toplevel is moved without a configure and must not pay for
    // one; and `relaid`, on the whole rectangle, for X — which is told where
    // it is and would otherwise draw its menus at the old place. The record
    // updates either way; it is what the next layout is compared against.
    let rect = Configured(width, height, resolved.box_.x, resolved.box_.y);
    let pending_size_differs = toplevel
        .as_ref()
        .is_some_and(|t| t.with_pending_state(|p| p.size != Some((width, height).into())));
    let resize =
        view.configured.map(Configured::size) != Some((width, height)) || pending_size_differs;
    let relaid = view.configured != Some(rect);
    view.configured = Some(rect);
    // Whether anything the renderer draws from just moved, spent at the end
    // where the rest of what this layout owes is recorded.
    let redraw = was
        != (
            view.box_,
            view.scale,
            view.clip,
            view.frame,
            view.floating,
            view.square,
            view.visible,
            view.placed,
        );
    // The two facts a layout can change that automatic HDR decides from: where
    // the window is — `output_covering` looks the output up under the box's
    // centre, so a window moved onto another monitor belongs to another screen
    // — and whether it is shown at all. `view.layout` is the path that does
    // both: it is what re-lays a fullscreen window out after a hotplug, and it
    // is what un-hides one after a workspace switch, without a `view.visible`
    // of its own (see the note above). Neither asked for the re-decision, so a
    // fullscreen HDR game whose old head went kept the SDR the release had
    // given it, on the monitor the shell had just moved it to.
    let moved_for_hdr = (was.0, was.6) != (view.box_, view.visible);

    // And say so when that is not the size the shell asked for.
    //
    // The clamp above is right — a client configured below its minimum is
    // entitled to ignore it, so asking is worse than not — but it was silent,
    // and a silent clamp leaves the shell holding a rectangle for a window
    // that is a different size. Every sum built on that rectangle is then
    // wrong by the difference: centring a dialog on its parent is out by half
    // of it, which is what this was found by.
    //
    // Only on a change, so a shell resending the same rectangle on every frame
    // of an animation is told once and not sixty times. The shell adopting the
    // size settles it: the next `view.layout` asks for what the client already
    // has, the clamp does nothing, and nothing more is sent.
    let mismatch = (width, height) != (resolved.box_.width, resolved.box_.height);
    let announce = resize && mismatch;
    let id = layout.id;

    if announce {
        state.notify(&viewport_ipc::Event::ViewConfigured { id, width, height });
    }

    // Sync tiled states so clients (e.g. terminals with cell snapping or CSD)
    // know whether the shell tiled or floated them, and configure on resize or
    // tiled state transition while still skipping steady animation moves.
    let tiled = !layout.floating;
    let tiled_changed = toplevel.as_ref().is_some_and(|toplevel| {
        toplevel.with_pending_state(|pending| {
            use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel;
            let mut changed = false;
            for state in [
                xdg_toplevel::State::TiledLeft,
                xdg_toplevel::State::TiledRight,
                xdg_toplevel::State::TiledTop,
                xdg_toplevel::State::TiledBottom,
            ] {
                changed |= if tiled {
                    pending.states.set(state)
                } else {
                    pending.states.unset(state)
                };
            }
            changed
        })
    });

    if resize || tiled_changed {
        if let Some(toplevel) = toplevel {
            if resize {
                toplevel.with_pending_state(|pending| {
                    pending.size = Some((width, height).into());
                });
            }
            state.queue_view_configure(id);
        }
    }

    // An X client is told its whole rectangle, position included: X has no
    // separate notion of "the compositor placed you", so a window that is
    // moved and not reconfigured believes it is still where it was and draws
    // its menus there.
    //
    // Unless it is fullscreen. Then the only rectangle it will accept is the
    // one it negotiated, and every frame of a shell animation in between is a
    // rectangle the client reads as its request having been refused: wine
    // leaves fullscreen again on the first configure that is not its own, and
    // a window that asked to cover its output has no journey left to make
    // anyway. The destination rectangle is sent once, by the grant path (see
    // `configure_x11_fullscreen`) and by the settled-rectangle branch below,
    // and the state is what the shell's rectangle falls back to when it stops
    // being fullscreen.
    //
    // And not when the client already holds this exact rectangle. The shell
    // lays every window out on every frame of an animation and Smithay's
    // `configure` has no identical-rectangle dedup — it sends a
    // ConfigureNotify and flushes every time — so every frame of *another*
    // window's animation used to be an X round trip and a client repaint for
    // every X window on the desk.
    //
    // Two records guard the skip, because either alone can be wrong here.
    // `relaid` — this rectangle against the previous layout's — cannot see
    // the configures other paths make: the map answer, a configure-request
    // answer, a fullscreen negotiation. `last_configure` is what Smithay
    // last actually sent, from wherever, and a configure that failed leaves
    // it untouched so the next layout tries again rather than believing the
    // client was told. Only when both say the client has it is the send
    // skipped; the toplevel above is spared by its size half and needs no
    // position at all.
    if let Some(x11) = window.x11_surface() {
        let x11_rect = smithay::utils::Rectangle::new(
            (resolved.box_.x, resolved.box_.y).into(),
            (width, height).into(),
        );
        if !x11.is_fullscreen() {
            if relaid || x11.last_configure() != x11_rect {
                if let Some(view) = state.views.get_mut(id) {
                    view.pending_x11_configure = Some(x11_rect);
                }
                state.queue_view_configure(id);
            }
        } else {
            // The one rectangle a fullscreen window may be configured with is
            // its output's — which is what the settled layout of a fullscreen
            // window is, and the only one that is safe to send while the state
            // stands. Without it a window that crossed onto another output
            // while fullscreen keeps covering the rectangle it started on.
            // Everything else here is a rectangle still in flight from some
            // animation, which is exactly the configure wine drops fullscreen
            // on and the reason this branch does not simply fall through.
            //
            // Deduplicated on `last_configure` alone rather than `relaid`:
            // the settled rectangle arrives more than once — the grant path
            // (see `configure_x11_fullscreen`) usually sent it first, and
            // transient layouts are skipped in between — and wine counts
            // configures.
            let settled = {
                let resolved_rect = smithay::utils::Rectangle::new(
                    (resolved.box_.x, resolved.box_.y).into(),
                    (resolved.box_.width, resolved.box_.height).into(),
                );
                state
                    .space
                    .outputs()
                    .any(|output| state.space.output_geometry(output) == Some(resolved_rect))
            };
            if settled && x11.last_configure() != x11_rect {
                if let Some(view) = state.views.get_mut(id) {
                    view.pending_x11_configure = Some(x11_rect);
                }
                state.queue_view_configure(id);
            }
        }
    }

    state
        .space
        .map_element(window, (resolved.box_.x, resolved.box_.y), false);

    // The frame that will carry this rectangle has not been drawn yet, so a
    // `drawn_at` from before it says nothing about it. Recording the debt here
    // is what lets `settle_undrawn_views` catch the case where no frame ever
    // pays it out — the new window that stays missing until something else
    // forces a redraw. See the note on that function.
    //
    // Only where something the renderer draws actually changed (`redraw`):
    // a layout that repeats the rectangle the window already wears — the
    // shell resending every window on every frame of another window's
    // animation — stamps no new debt. Recording one anyway made
    // `drawn_at` look stale against a `placed_at` no frame was ever asked
    // to pay, so the watchdog warned about a window already on screen and
    // asked for redraws an idle desk did not need; resetting `redraw_asks`
    // also restarted its stages on a window it was already watching.
    if redraw {
        state.undrawn_pending = true;
        if let Some(view) = state.views.get_mut(id) {
            view.placed_at = Some(std::time::Instant::now());
            view.redraw_asks = 0;
        }
    }

    // Mapping puts a window on top of the stack, and the shell lays every
    // window out on every frame of an animation — so the last one it happened
    // to send ended up in front, which is a floating window disappearing
    // behind the tiled ones it is supposed to sit over. Stacking follows
    // focus, as it does in C (`src/xdg_shell.c:940`), so the focused window
    // goes back on top.
    if state.focused != layout.id {
        if let Some(window) = state
            .views
            .get(state.focused)
            .map(|view| view.window.clone())
        {
            state.space.raise_element(&window, false);
        }
    }

    // And whatever the focused window is, the floats stay over it.
    //
    // Owed rather than done: the shell lays every window out on every frame of
    // an animation, and the stack that comes out of eight of those is the stack
    // that comes out of the first. `settle` does it once, before anything can
    // look — see the note on `apply` for why nothing can look before then.
    state.needs_restack = true;

    // A window that just crossed onto another monitor is being shown in a
    // different colour space than the one it was drawing for. Nothing else
    // notices: the outputs themselves did not change, so `notify_output_colour`
    // never runs, and a client that asked once would keep the answer it got on
    // the screen it started on.
    //
    // Owed for the same reason, and here there is not even a reader to be
    // early for: the answer is an event to a client, and a client cannot see
    // one that has not been flushed yet.
    state.needs_colour_notify = true;

    // And auto-HDR, for the same reason and on the same event: which screen a
    // fullscreen window covers is decided from the rectangle it was laid out
    // at, and a window carried to another monitor keeps its fullscreen state
    // and its switch's owner — so nothing else in the move would re-examine
    // the screens, and the one it left stayed in HDR for ever. On a change
    // only: the shell lays out every window on every frame of an animation.
    if moved {
        state.auto_hdr_pending = true;
    }

    // And the taskbars: a window that crossed onto another monitor belongs in
    // a different monitor's list now. Owed like the rest, but per view:
    // `settle` asks about only the views a run of `view.layout` messages named,
    // and `set_outputs` diffs each against what it last sent, so an unchanged
    // window sends nothing. See `foreign_outputs_dirty`.
    if !state.foreign_outputs_dirty.contains(&layout.id) {
        state.foreign_outputs_dirty.push(layout.id);
    }

    // And pixels, where they changed. A window moved, re-clipped, re-framed
    // or shown back up is drawn somewhere it was not, and no commit follows
    // to mark that — the client did nothing. `render_if_needed` draws for
    // `needs_render` and nothing else, so a script's one `view.layout` on a
    // still desk, or the watchdog's rescue columns with the shell dead, left
    // the change on the floor until something unrelated drew. A layout
    // that changed none of it — the shell resending the same rectangle on
    // every frame of some other window's animation — needs no redraw and
    // gets no mark.
    if redraw {
        state.needs_render = true;
    }

    // And the same mark for the screen-side decision, on the facts it reads
    // rather than all of `redraw`: a re-decision costs a connector read per
    // output that could claim a screen, and a shell resending the same
    // rectangle on every frame of an animation changes none of them.
    if moved_for_hdr {
        state.auto_hdr_pending = true;
    }
}

pub fn focus_view(state: &mut ViewportState, id: u32) {
    // The workspace-switch warp is owed to the first focus after the switch,
    // whichever window that is. Take it now so an early return below — locked,
    // or a window that cannot be focused — cannot leave it armed for a later,
    // unrelated focus to inherit.
    let workspace_warp = std::mem::take(&mut state.pending_workspace_warp);
    // A locked session has one destination for the keyboard, and this is not
    // it. The IPC path and the foreign-toplevel request already refuse while
    // locked; this is the floor under every caller, including the portal
    // picker whose focus restore runs as the chooser comes down.
    if state.locked {
        tracing::debug!("ignoring focus for view {id} while the session is locked");
        return;
    }
    // Activation is also restore. This covers shell taskbars, foreign
    // toplevels, and direct IPC with one rule rather than leaving a focused
    // surface omitted from layout.
    if state
        .views
        .get(id)
        .is_some_and(|view| view.mapped && view.minimized)
    {
        if !set_view_minimized(state, id, false) {
            return;
        }
        state.notify_minimized(id, false);
    }
    // By window, not by surface: an X11 window's surface would take the
    // keyboard on the Wayland side while the X server went on believing
    // nothing was focused.
    let Some(focus) = state
        .views
        .get(id)
        .filter(|view| view.mapped)
        .and_then(|view| crate::keyboard_focus::KeyboardFocus::for_window(&view.window))
    else {
        return;
    };
    // Through `set_keyboard_focus`, which releases a client keyboard grab
    // (XWayland XGrabKeyboard, a popup menu) that would otherwise swallow the
    // change and leave keys going to the old surface.
    let serial = SERIAL_COUNTER.next_serial();
    state.set_keyboard_focus(Some(focus), serial);
    if let Some(view) = state.views.get(id) {
        let window = view.window.clone();
        // Raised without activating: `notify_focus` owns that, because the
        // state Smithay sets here only reaches the client on a configure and a
        // raise sends none.
        state.space.raise_element(&window, false);
    }
    state.restack();
    state.notify_focus(id);
    // Moving the keyboard is the other way a capture stops being the pointer
    // of this desk: focus_view is the whole of the compositor's focus changes,
    // and a locked window that is no longer the front of the desk must not go
    // on holding the cursor. The refresh is what sends the leave.
    let _ = state.refresh_pointer_focus();
    // The switch asked for the pointer here: the centre of the window just
    // focused, through the same absolute path a scripted move takes, so the
    // warp is subject to the same clamping and constraints as any other move.
    // A window with no placed geometry has no centre to name and is left
    // alone; the pointer stays where the switch found it.
    if workspace_warp {
        let centre = state.views.get(id).and_then(|view| {
            state.space.element_bbox(&view.window).map(|bbox| {
                (
                    bbox.loc.x as f64 + bbox.size.w as f64 / 2.0,
                    bbox.loc.y as f64 + bbox.size.h as f64 / 2.0,
                )
            })
        });
        if let Some((x, y)) = centre {
            state.inject_pointer(x, y);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The screen a fullscreen window claims is decided from its rectangle, so
    /// a layout that moves the window has to mark an auto-HDR turn: a window
    /// carried to another monitor while fullscreen keeps its state and its
    /// switch's owner, so nothing else in the move would re-examine the
    /// screens. A layout that repeats the rectangle must not mark one — the
    /// shell sends a layout per window on every frame of every animation.
    #[test]
    fn a_layout_that_moves_a_window_marks_an_auto_hdr_turn() {
        let mut h = crate::handlers::test_client::Harness::new("hdr-move");
        let (id, _surface, _xdg, _toplevel, _buffer) = h.create_and_map(120, 90, "hdr-move");
        h.layout(id, 400, 300, false);
        h.state.auto_hdr_pending = false;

        h.layout(id, 400, 300, false);
        assert!(
            !h.state.auto_hdr_pending,
            "an unchanged rectangle re-examines nothing"
        );

        h.layout(id, 800, 600, false);
        assert!(
            h.state.auto_hdr_pending,
            "a moved window has to decide its screen again"
        );
    }

    #[test]
    fn an_empty_crop_is_a_crop_and_a_misplaced_one_is_not() {
        let window = viewport_ipc::geometry::Box::new(10, 20, 300, 200);
        let full = viewport_ipc::geometry::Box::new(0, 0, 1920, 1080);
        assert_eq!(usable_clip(1, Some(full), window, true), Some(full));
        // Empty in either direction is how the scrolling strip hides a column
        // scrolled out of view. Honoured, not "fixed".
        let empty_width = viewport_ipc::geometry::Box::new(10, 20, 0, 200);
        let empty_height = viewport_ipc::geometry::Box::new(10, 20, 300, 0);
        assert_eq!(
            usable_clip(1, Some(empty_width), window, true),
            Some(empty_width)
        );
        assert_eq!(
            usable_clip(1, Some(empty_height), window, true),
            Some(empty_height)
        );
        // Has area and lands somewhere else entirely: that cannot be the
        // shell's own intersection, so it is dropped and the window drawn.
        assert_eq!(
            usable_clip(
                1,
                Some(viewport_ipc::geometry::Box::new(-500, -500, 300, 200)),
                window,
                true
            ),
            None
        );
        // Touching only at an edge cannot carry any of the window either.
        assert_eq!(
            usable_clip(
                1,
                Some(viewport_ipc::geometry::Box::new(310, 20, 300, 200)),
                window,
                true
            ),
            None
        );
        // Half over the edge of its own column is the case the crop exists
        // for, and it is kept.
        let half = viewport_ipc::geometry::Box::new(-150, 0, 300, 200);
        assert_eq!(usable_clip(1, Some(half), window, true), Some(half));
        assert_eq!(usable_clip(1, None, window, true), None);
    }

    #[test]
    fn a_negative_crop_is_the_empty_one_rather_than_a_poisoned_rectangle() {
        let window = viewport_ipc::geometry::Box::new(10, 20, 300, 200);
        // A negative dimension means what the empty one does — "none of
        // this window" — and is clamped to it on the way in, because the
        // rectangle the renderer builds from the clip carries a size that
        // is only ever non-negative. Before the clamp these reached that
        // construction as-is: a debug build panicked in it and a release
        // one drew from a rectangle whose far edge was below its origin.
        assert_eq!(
            usable_clip(
                1,
                Some(viewport_ipc::geometry::Box::new(10, 20, -5, 200)),
                window,
                true
            ),
            Some(viewport_ipc::geometry::Box::new(10, 20, 0, 200))
        );
        assert_eq!(
            usable_clip(
                1,
                Some(viewport_ipc::geometry::Box::new(10, 20, 300, -1)),
                window,
                true
            ),
            Some(viewport_ipc::geometry::Box::new(10, 20, 300, 0))
        );
        // Both directions at once, for the compositor that miscounted twice.
        assert_eq!(
            usable_clip(
                1,
                Some(viewport_ipc::geometry::Box::new(10, 20, -5, -1)),
                window,
                true
            ),
            Some(viewport_ipc::geometry::Box::new(10, 20, 0, 0))
        );
    }

    /// A clip at the far edge of the coordinate space is dropped, not
    /// stored: it survived the saturating meets-test and reached the
    /// renderer's `Rectangle` unchecked.
    #[test]
    fn a_clip_outside_the_layout_bound_is_dropped() {
        let window = viewport_ipc::geometry::Box::new(10, 20, 300, 200);
        assert_eq!(
            usable_clip(
                1,
                Some(viewport_ipc::geometry::Box::new(i32::MAX, 20, 300, 200)),
                window,
                true
            ),
            None
        );
        // Origin inside the bound, far edge past it: also dropped.
        assert_eq!(
            usable_clip(
                1,
                Some(viewport_ipc::geometry::Box::new(
                    crate::output_management::MAX_LAYOUT_COORD,
                    20,
                    300,
                    200
                )),
                window,
                true
            ),
            None
        );
        // The empty spelling at a nonsense origin is dropped too, rather
        // than stored as an unchecked rectangle.
        assert_eq!(
            usable_clip(
                1,
                Some(viewport_ipc::geometry::Box::new(i32::MAX, 20, 0, 200)),
                window,
                true
            ),
            None
        );
    }

    #[test]
    fn a_client_is_never_configured_below_its_minimum() {
        // It would be entitled to ignore the configure and commit whatever
        // size it liked, leaving the window overflowing the shell's hole.
        assert_eq!(configure_size((100, 50), (200, 80)), (200, 80));
        // Zero means unconstrained on that axis.
        assert_eq!(configure_size((2540, 1390), (0, 0)), (2540, 1390));
        assert_eq!(configure_size((2540, 10), (0, 39)), (2540, 39));
    }

    #[test]
    fn a_move_is_not_a_resize() {
        // The shell resends the whole rectangle on every frame of an
        // animation. A window sliding across the screen changes position sixty
        // times a second and its size not at all, and every configure is a
        // round trip — so the size decides whether one is sent, and the
        // position never does.
        let first = configure_size((2540, 1390), (6, 39));
        let moved = configure_size((2540, 1390), (6, 39));
        assert_eq!(first, moved, "a move must not look like a resize");

        let resized = configure_size((1270, 1390), (6, 39));
        assert_ne!(first, resized, "a real resize must still be seen");
    }

    /// A layout is where the auto-HDR decision reads a window's place from —
    /// `output_covering` finds the output under the box's centre — and it is
    /// also what un-hides a window, since the shell shows one back up by
    /// laying it out. Neither asked for a re-decision, so after a hotplug the
    /// shell re-laid a fullscreen HDR game onto the surviving monitor and
    /// nothing switched it: the dead head's record had been released, and no
    /// `view.visible` or `view.fullscreen` followed to mark the move.
    ///
    /// The function cannot be driven from a test — it needs a `ViewportState`
    /// — so its shape is pinned on the source, as the auto-HDR decision test
    /// pins `sync_auto_hdr`: the mark, and the two facts it is made on.
    #[test]
    fn a_layout_that_moves_or_shows_a_window_asks_for_the_hdr_re_decision() {
        let source = include_str!("view.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source
            .find("pub(super) fn view_layout(")
            .expect("view_layout in view.rs");
        let rest = &source[start..];
        let end = rest.find("\npub fn focus_view").unwrap_or(rest.len());
        let body = &rest[..end];
        assert!(
            body.contains("state.auto_hdr_pending = true;"),
            "a layout that moves a fullscreen window onto another monitor has to ask \
             whether a screen should follow it into HDR"
        );
        assert!(
            body.contains("(was.0, was.6) != (view.box_, view.visible)"),
            "the mark belongs on the box and the visibility, the facts the decision \
             reads — not on every layout, which the shell sends sixty times a second \
             during an animation"
        );
    }

    /// Minimizing takes the window out of the Space, so un-minimizing has to
    /// put it back: off-Space nothing renders the window, and the raise and
    /// pointer warp `focus_view` runs on the way to it look the Space up for
    /// an element that is no longer there. A window the shell is not showing
    /// (another workspace) stays out until `view.visible` returns it.
    #[test]
    fn unminimizing_a_shown_window_puts_it_back_in_the_space() {
        use viewport_ipc::Request;

        let mut h = crate::handlers::test_client::Harness::new("unminimize-remaps");
        let (id, _surface, _xdg, _toplevel, _buffer) =
            h.create_and_map(200, 150, "unminimize-remaps");
        h.layout(id, 200, 150, false);
        let window = h.state.views.get(id).unwrap().window.clone();
        let placed: Option<smithay::utils::Rectangle<i32, smithay::utils::Logical>> = Some(
            smithay::utils::Rectangle::new((10, 20).into(), (200, 150).into()),
        );
        assert_eq!(
            h.state.space.element_geometry(&window),
            placed,
            "the layout put the window in the Space where the shell asked"
        );

        h.state.handle_request(Request::ViewMinimized {
            id,
            minimized: true,
        });
        assert!(h.state.views.get(id).unwrap().minimized);
        assert_eq!(
            h.state.space.element_geometry(&window),
            None,
            "minimizing takes the window out of the Space"
        );

        h.state.needs_render = false;
        h.state.handle_request(Request::ViewMinimized {
            id,
            minimized: false,
        });
        assert!(!h.state.views.get(id).unwrap().minimized);
        assert_eq!(
            h.state.space.element_geometry(&window),
            placed,
            "un-minimizing a placed, shown window maps it back where it was"
        );
        assert!(
            h.state.needs_render,
            "and the renderer is told, or the restored window stays invisible"
        );

        // Hidden on another workspace: un-minimizing alone must not show it
        // here; the `visible` return is what brings it back.
        h.state
            .handle_request(Request::ViewVisible { id, visible: false });
        h.state.handle_request(Request::ViewMinimized {
            id,
            minimized: true,
        });
        h.state.handle_request(Request::ViewMinimized {
            id,
            minimized: false,
        });
        assert_eq!(
            h.state.space.element_geometry(&window),
            None,
            "a hidden window stays out of the Space when un-minimized"
        );
        h.state
            .handle_request(Request::ViewVisible { id, visible: true });
        assert_eq!(
            h.state.space.element_geometry(&window),
            placed,
            "and `visible true` is what returns it"
        );
    }

    /// Restoring a minimized window puts it back under the pointer, so the
    /// pointer has to re-enter it: the minimize arm recomputed pointer focus
    /// and sent the leave, but the restore arm mapped the window back with no
    /// re-hit-test, leaving hover and scroll on the stale target until motion.
    #[test]
    fn restoring_a_minimized_window_re_aims_the_pointer_at_it() {
        use viewport_ipc::Request;

        let mut h = crate::handlers::test_client::Harness::new("restore-pointer");
        let (id, ..) = h.create_and_map(200, 150, "restore-pointer");
        h.layout(id, 200, 150, false);
        h.pump();
        h.state.handle_request(Request::ViewFocus { id });
        h.pump();
        // Inside the laid-out box: layout() puts it at (10, 20), 200x150.
        h.state.inject_pointer(50.0, 50.0);
        h.pump();
        assert!(
            h.client.pointer_pos.is_some(),
            "the pointer never entered the window"
        );

        h.state.handle_request(Request::ViewMinimized {
            id,
            minimized: true,
        });
        h.pump();
        assert_eq!(
            h.client.pointer_pos, None,
            "minimizing a window under the pointer sends it the leave"
        );

        h.state.handle_request(Request::ViewMinimized {
            id,
            minimized: false,
        });
        h.pump();
        assert!(
            h.client.pointer_pos.is_some(),
            "the restored window never got the pointer back under a stationary cursor"
        );
    }

    /// A compositor-initiated focus change must not be silently dropped
    /// because a client holds a keyboard grab (XWayland `XGrabKeyboard`, a
    /// popup grab): the grab is released when the target is not what the grab
    /// itself is focused on, and left alone when it is.
    #[test]
    fn focus_changes_release_a_client_keyboard_grab_for_another_surface() {
        use smithay::backend::input::{InputTime, KeyState};
        use smithay::input::keyboard::{
            GrabStartData, KeyboardGrab, KeyboardInnerHandle, Keycode, ModifiersState,
        };
        use smithay::utils::{Serial, SERIAL_COUNTER};

        struct StubGrab {
            start: GrabStartData<ViewportState>,
        }

        impl KeyboardGrab<ViewportState> for StubGrab {
            fn input(
                &mut self,
                data: &mut ViewportState,
                handle: &mut KeyboardInnerHandle<'_, ViewportState>,
                keycode: Keycode,
                state: KeyState,
                modifiers: Option<ModifiersState>,
                serial: Serial,
                time: InputTime,
            ) {
                handle.input(data, keycode, state, modifiers, serial, time);
            }

            fn input_repeat(
                &mut self,
                data: &mut ViewportState,
                handle: &mut KeyboardInnerHandle<'_, ViewportState>,
                keycode: Keycode,
                serial: Serial,
                time: InputTime,
            ) {
                handle.input_repeat(data, keycode, serial, time);
            }

            fn set_focus(
                &mut self,
                _data: &mut ViewportState,
                _handle: &mut KeyboardInnerHandle<'_, ViewportState>,
                _focus: Option<crate::keyboard_focus::KeyboardFocus>,
                _serial: Serial,
            ) {
                // Mirrors `XWaylandKeyboardGrab` while its resource is alive.
            }

            fn start_data(&self) -> &GrabStartData<ViewportState> {
                &self.start
            }

            fn unset(&mut self, _data: &mut ViewportState) {}
        }

        use viewport_ipc::Request;

        let mut h = crate::handlers::test_client::Harness::new("grab-focus");
        let (a, ..) = h.create_and_map(200, 150, "grab-a");
        let (b, ..) = h.create_and_map(200, 150, "grab-b");
        h.layout(a, 200, 150, false);
        h.layout(b, 200, 150, false);
        h.pump();
        h.state.handle_request(Request::ViewFocus { id: a });
        h.pump();
        let focus_a = crate::keyboard_focus::KeyboardFocus::for_window(
            &h.state.views.get(a).expect("view a").window,
        )
        .expect("focus a");
        let focus_b = crate::keyboard_focus::KeyboardFocus::for_window(
            &h.state.views.get(b).expect("view b").window,
        )
        .expect("focus b");

        let keyboard = h.state.seat.get_keyboard().expect("keyboard");
        keyboard.set_grab(
            &mut h.state,
            StubGrab {
                start: GrabStartData {
                    focus: Some(focus_a.clone()),
                },
            },
            SERIAL_COUNTER.next_serial(),
        );
        assert!(keyboard.is_grabbed());

        // Focusing the surface the grab is already on is not a steal.
        h.state.handle_request(Request::ViewFocus { id: a });
        assert!(
            keyboard.is_grabbed(),
            "a focus change to the grab's own focus must leave the grab alone"
        );

        h.state.handle_request(Request::ViewFocus { id: b });
        h.pump();
        assert_eq!(h.state.focused, b);
        assert!(
            !keyboard.is_grabbed(),
            "a focus change to another surface must release the grab"
        );
        assert_eq!(
            keyboard.current_focus(),
            Some(focus_b),
            "the keyboard must actually hold the newly focused surface"
        );
    }

    /// A layout that changes nothing the renderer draws must not restart the
    /// undrawn-view watchdog: the shell resends every window's rectangle on
    /// every frame of every animation, and stamping a fresh `placed_at` with
    /// no frame asked to pay it made `drawn_at` read stale, so the watchdog
    /// warned about a window already on screen and asked idle outputs for
    /// redraws — resetting its stages on a window it was already watching.
    #[test]
    fn a_no_op_layout_does_not_restamp_the_undrawn_watchdog() {
        let mut h = crate::handlers::test_client::Harness::new("noop-layout");
        let (id, _surface, _xdg, _toplevel, _buffer) = h.create_and_map(200, 150, "noop-layout");
        h.layout(id, 200, 150, false);
        let placed_at = h.state.views.get(id).unwrap().placed_at.expect("stamped");
        assert!(
            h.state.undrawn_pending,
            "a real placement does record the debt"
        );

        // As if the watchdog had settled the window and already asked twice.
        h.state.undrawn_pending = false;
        h.state.views.get_mut(id).unwrap().redraw_asks = 2;

        h.layout(id, 200, 150, false);
        let view = h.state.views.get(id).unwrap();
        assert_eq!(
            view.placed_at.expect("still stamped"),
            placed_at,
            "repeating the rectangle does not move the placement time"
        );
        assert!(!h.state.undrawn_pending, "and records no new debt");
        assert_eq!(view.redraw_asks, 2, "nor restarts the watchdog's asks");

        std::thread::sleep(std::time::Duration::from_millis(2));
        h.layout(id, 300, 150, false);
        let view = h.state.views.get(id).unwrap();
        assert!(
            view.placed_at.expect("stamped") > placed_at,
            "a changed rectangle is a new placement, stamped afresh"
        );
        assert!(h.state.undrawn_pending);
        assert_eq!(view.redraw_asks, 0);
    }

    /// The fullscreen X11 configure is sent at once, outside the batch
    /// coalescing `view_layout` configures go through — so it has to cancel
    /// the coalesced tiled rectangle an earlier layout in the same batch
    /// queued, or that stale rectangle flushes at batch end on top of the
    /// fullscreen one and resizes the window back to its tile. The clear
    /// also precedes the already-sent dedup: a client holding the fullscreen
    /// rectangle must not be sent the tiled one behind it either. There is
    /// no X11 surface in the harness to drive this through, so the order is
    /// pinned on the source.
    #[test]
    fn a_fullscreen_x11_configure_clears_the_coalesced_one_it_supersedes() {
        let source = include_str!("view.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source
            .find("fn configure_x11_fullscreen")
            .expect("configure_x11_fullscreen in view.rs");
        let rest = &source[start..];
        let end = rest.find("\n/// Set or unset").unwrap_or(rest.len());
        let body = &rest[..end];

        let clear = body
            .find("view.pending_x11_configure = None;")
            .expect("the coalesced configure is cleared");
        let dedup = body
            .find("x11.last_configure() == rect")
            .expect("the already-sent check");
        let send = body
            .find("x11.configure(rect)")
            .expect("the immediate send");
        assert!(
            clear < dedup && dedup < send,
            "the stale rectangle is dropped before the dedup can return and \
             before the fullscreen send replaces it"
        );
    }
}
